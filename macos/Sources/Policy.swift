import AppKit
import Foundation

// The user's Computer Use policy: which apps and sites the agent may use.
//
// A JSON file — COMPUTER_USE_POLICY if set, else policy.json in the support
// directory — shaped like
//
//   { "apps":  { "Keychain Access": "block", "com.apple.MobileSMS": "ask", "Slack": "read" },
//     "sites": { "bank.example": "block", "mail.google.com": "ask", "*": "allow" } }
//
// "foreground" (one rule, not a map) says whether the agent may take the
// screen from the user: bring an app to the front or raise a Chrome tab's
// window. Under block those calls refuse with foreground_required and work that
// runs in the background still goes ahead; a tool argument cannot override it.
//
// Each rule is allow, ask (the user approves once per server process) or
// block. An app can also be read: the agent may look at it but never act in it,
// so every check says which of the two the call is (AppAccess). Apps match their name or bundle id exactly, ignoring case; sites match
// a host and its subdomains, and the most specific pattern wins. "*" sets the
// default, which is otherwise allow. The file is re-read whenever it changes.
//
// Site rules are enforced by the Chrome extension, which knows what page a tab
// is on at the moment of the action; this side only forwards them. A file that
// does not parse blocks everything it could have covered rather than being
// ignored: a typo must not quietly turn a block into an allow. Same format and
// behaviour as windows-linux/src/policy.rs.

enum PolicyRule: String {
    case allow, ask, block
    /// Apps only: reading is allowed, acting is not (#140).
    case read

    init?(text: Any?, forApp: Bool = false) {
        guard let text = text as? String,
              let rule = PolicyRule(rawValue: text.trimmingCharacters(in: .whitespaces).lowercased()),
              forApp || rule != .read else { return nil }
        self = rule
    }

    /// How much a rule holds back a call, to pick between rules that disagree.
    func strictness(_ access: AppAccess) -> Int {
        switch self {
        case .allow: return 0
        case .read: return access == .read ? 1 : 3
        case .ask: return 2
        case .block: return 4
        }
    }
}

/// What a call does to the app it names or reaches.
enum AppAccess {
    /// Reads or captures it and leaves it, its windows included, as it is.
    case read
    /// Anything else: input, window changes, menus, activating, quitting, launching.
    case act
}

struct Policy {
    var apps: [(pattern: String, rule: PolicyRule)] = []
    var sites: [(pattern: String, rule: PolicyRule)] = []
    /// Taking the foreground; nil means allow.
    var foreground: PolicyRule?
    /// browser_evaluate: off unless the file says "evaluate": "allow".
    var evaluate: PolicyRule?
    /// Why the file could not be used, when it exists but is not valid.
    var error: String?

    static func parse(_ data: Data) -> Result<Policy, String> {
        guard let root = try? JSONSerialization.jsonObject(with: data) else {
            return .failure("not valid JSON")
        }
        guard let object = root as? [String: Any] else {
            return .failure("the top level must be an object with \"apps\", \"sites\", \"foreground\" and/or \"evaluate\"")
        }
        var policy = Policy()
        if let value = object["foreground"], !(value is NSNull) {
            guard let rule = PolicyRule(text: value) else { return .failure("\"foreground\" must be \"allow\", \"ask\" or \"block\"") }
            policy.foreground = rule
        }
        if let value = object["evaluate"], !(value is NSNull) {
            // No ask: a prompt cannot show the user what the code will do.
            guard let rule = PolicyRule(text: value), rule != .ask else { return .failure("\"evaluate\" must be \"allow\" or \"block\"") }
            policy.evaluate = rule
        }
        for key in ["apps", "sites"] {
            guard let value = object[key], !(value is NSNull) else { continue }
            guard let map = value as? [String: Any] else {
                return .failure("\"\(key)\" must be an object of pattern → rule")
            }
            var rules: [(pattern: String, rule: PolicyRule)] = []
            for (pattern, raw) in map {
                guard let rule = PolicyRule(text: raw, forApp: key == "apps") else {
                    return .failure("\"\(key)\".\"\(pattern)\" must be "
                        + (key == "apps" ? "\"allow\", \"ask\", \"read\" or \"block\"" : "\"allow\", \"ask\" or \"block\""))
                }
                rules.append((pattern.trimmingCharacters(in: .whitespaces).lowercased(), rule))
            }
            if key == "apps" { policy.apps = rules } else { policy.sites = rules }
        }
        return .success(policy)
    }

    /// The rule for an app, matched on its name or bundle id. When rules for
    /// the two disagree, the one stricter about this access holds.
    func appRule(name: String, id: String, _ access: AppAccess) -> PolicyRule {
        if error != nil { return .block }
        let name = name.lowercased(), id = id.lowercased()
        let named = apps.filter { $0.pattern != "*" && ($0.pattern == name || $0.pattern == id) }.map(\.rule)
        if let strictest = named.max(by: { $0.strictness(access) < $1.strictness(access) }) { return strictest }
        return apps.first(where: { $0.pattern == "*" })?.rule ?? .allow
    }

    /// Whether a rule names this app, rather than only "*" covering it.
    func names(name: String, id: String) -> Bool {
        let name = name.lowercased(), id = id.lowercased()
        return apps.contains { $0.pattern != "*" && ($0.pattern == name || $0.pattern == id) }
    }

    /// Whether the agent may take the foreground. A broken file blocks it,
    /// like everything else the file could have covered.
    var foregroundRule: PolicyRule { error != nil ? .block : (foreground ?? .allow) }

    /// Whether browser_evaluate may run. Off by default, and off when the file is broken.
    var evaluateAllowed: Bool { error == nil && evaluate == .allow }

    var hasAppRules: Bool { !apps.isEmpty || error != nil }
    var hasSiteRules: Bool { !sites.isEmpty }
    var sitesAsk: Bool { sites.contains { $0.rule == .ask } }
    var sitesPayload: [[String: String]] { sites.map { ["pattern": $0.pattern, "rule": $0.rule.rawValue] } }
}

enum PolicyStore {
    private static let lock = NSLock()
    private static var cachedPath: String?
    private static var cachedStamp: (Date, Int)?
    private static var cached = Policy()
    /// Read when the file was old enough for its stamp to tell.
    private static var cachedSettled = false
    /// A file this new may be written again without its time or size moving, so
    /// it is read again every time until it is older.
    private static let settledAfter: TimeInterval = 3
    private static var approved: Set<String> = []

    static var path: String {
        if let explicit = Identity.current.tunable("POLICY"), !explicit.trimmingCharacters(in: .whitespaces).isEmpty {
            return explicit
        }
        return Identity.current.supportDirectory.appendingPathComponent("policy.json").path
    }

    /// The current policy, re-read only when the file's path, size or mtime moved.
    static func current() -> Policy {
        lock.lock()
        defer { lock.unlock() }
        let path = self.path
        let attributes = try? FileManager.default.attributesOfItem(atPath: path)
        let stamp = attributes.map {
            (($0[.modificationDate] as? Date) ?? .distantPast, ($0[.size] as? NSNumber)?.intValue ?? 0)
        }
        let settled = stamp.map { Date().timeIntervalSince($0.0) > settledAfter } ?? true
        if settled, cachedSettled, path == cachedPath, stamp?.0 == cachedStamp?.0, stamp?.1 == cachedStamp?.1 { return cached }
        var policy = Policy()
        if stamp != nil {
            if let data = FileManager.default.contents(atPath: path) {
                switch Policy.parse(data) {
                case .success(let parsed): policy = parsed
                case .failure(let reason):
                    policy.error = "the Computer Use policy file \(path) is invalid: \(reason)"
                }
            } else {
                policy.error = "the Computer Use policy file \(path) cannot be read"
            }
        }
        cachedPath = path
        cachedStamp = stamp
        cachedSettled = settled
        cached = policy
        return policy
    }

    /// nil when browser_evaluate may run; otherwise the refusal.
    static func checkEvaluate() -> String? {
        let policy = current()
        if let error = policy.error { return "error: \(error) — fix it before using the browser" }
        if policy.evaluateAllowed { return nil }
        return "error: browser_evaluate is off. The user can turn it on by setting \"evaluate\": \"allow\" in policy.json (\(path)); site rules still apply."
    }

    /// Whether the app may be read without asking: allowed outright, or already
    /// approved this session. For listings, which must not put up prompts.
    static func quietlyAllowed(name: String, id: String) -> Bool {
        switch current().appRule(name: name, id: id, .read) {
        case .allow, .read: return true
        case .block: return false
        case .ask:
            lock.lock()
            defer { lock.unlock() }
            return approved.contains(id.lowercased())
        }
    }

    /// What list_apps says instead of an app's windows when the rules keep
    /// them from being read; nil when they may be.
    static func listingNote(name: String, id: String) -> String? {
        if quietlyAllowed(name: name, id: id) { return nil }
        return current().appRule(name: name, id: id, .read) == .ask ? "the user's rules ask before it is used" : "blocked by the user's rules"
    }

    /// Whether the rules let the agent read this app and nothing more.
    static func isReadOnly(_ app: NSRunningApplication) -> Bool {
        let name = app.localizedName ?? "this app"
        return current().appRule(name: name, id: app.bundleIdentifier ?? name, .act) == .read
    }

    /// The refusal for a call that names a running app the agent may not act
    /// in, though it would change nothing there; nil otherwise. Never prompts.
    static func refuseNamed(_ app: NSRunningApplication) -> String? {
        let name = app.localizedName ?? "this app"
        switch current().appRule(name: name, id: app.bundleIdentifier ?? name, .act) {
        case .allow, .ask: return nil
        case .read, .block: return checkApp(app)
        }
    }

    /// checkApp for the process about to receive input, by pid. A process that
    /// is not an ordinary app (a menu bar extra, the service that draws another
    /// app's open and save panels) is held to rules that name it, not to "*".
    static func checkReceiver(_ pid: pid_t) -> String? {
        let policy = current()
        guard policy.hasAppRules, let app = NSRunningApplication(processIdentifier: pid) else { return nil }
        let name = app.localizedName ?? "this app"
        guard policy.error != nil || app.activationPolicy == .regular
            || policy.names(name: name, id: app.bundleIdentifier ?? name) else { return nil }
        return checkApp(app)
    }

    /// checkApp for acting on element ids: they came from a snapshot the rules
    /// allowed, but being allowed to read an app is not being allowed to act in
    /// it (#140). Checks the app that was read and, for an element another
    /// process draws in its window, that process. point_at only shows where the
    /// element is; in remote control the user is the one driving.
    static func checkElements(_ tool: String, _ args: [String: Any]) -> String? {
        guard tool != "point_at", !RemoteControl.isEnabled, current().hasAppRules else { return nil }
        let ids = ["element_id", "from_element_id", "to_element_id"].compactMap { args[$0] as? String }
        guard !ids.isEmpty else { return nil }
        if let refusal = checkSnapshotApp() { return refusal }
        for id in ids {
            let owner = Registry.text(id)?.pid ?? Registry.get(id).flatMap { pidOf($0) }
            if let owner, owner != Registry.targetPid, let refusal = checkReceiver(owner) { return refusal }
        }
        return nil
    }

    /// checkApp for the app get_app_state last read, which input that names no
    /// app goes to.
    static func checkSnapshotApp() -> String? {
        guard let pid = Registry.targetPid, let app = NSRunningApplication(processIdentifier: pid) else { return nil }
        return checkApp(app)
    }

    /// nil when the app may be used; otherwise the error line for the model.
    /// A call that only reads says so: one that forgets to is held to `act`.
    static func checkApp(_ app: NSRunningApplication, _ access: AppAccess = .act) -> String? {
        let name = app.localizedName ?? "this app"
        return checkApp(name: name, id: app.bundleIdentifier ?? name, access)
    }

    /// The same check by name and bundle id, for an app that is not running
    /// yet (launch_app).
    static func checkApp(name: String, id: String, _ access: AppAccess = .act) -> String? {
        let policy = current()
        guard policy.hasAppRules else { return nil }
        if let error = policy.error { return "error: \(error) — fix it before using apps" }
        switch policy.appRule(name: name, id: id, access) {
        case .allow:
            return nil
        case .read:
            if access == .read { return nil }
            return "error: \(name) is read-only under the user's Computer Use policy: you may look at it (get_app_state, wait_for, "
                + "list_windows, screenshot) but not act in it, and nothing was done — do not try to reach it another way"
        case .block:
            return "error: \(name) is blocked by the user's Computer Use policy — do not try to reach it another way"
        case .ask:
            return askOnce(
                id.lowercased(),
                title: "Let the agent use \(name)?",
                detail: "Your Computer Use policy asks before the agent reads or controls this app. "
                    + "Allowing it lasts until this agent session ends.",
                refusal: "error: the user declined to let the agent use \(name)")
        }
    }

    /// nil when the user approved `key` this session, now or earlier; otherwise
    /// `refusal`. The lock is not held while the prompt is up.
    private static func askOnce(_ key: String, title: String, detail: String, refusal: String) -> String? {
        lock.lock()
        let known = approved.contains(key)
        lock.unlock()
        if known { return nil }
        guard confirm(title: title, detail: detail) else { return refusal }
        lock.lock()
        approved.insert(key)
        lock.unlock()
        return nil
    }

    /// nil when the agent may take the screen to `action` (what is about to come
    /// to the front, in words); otherwise the error line. Called before anything
    /// moves, so a refusal leaves the user's screen as it was. Remote control is
    /// exempt: there the user is the one driving.
    static func checkForeground(_ action: String) -> String? {
        if RemoteControl.isEnabled { return nil }
        let policy = current()
        switch policy.foregroundRule {
        case .allow:
            return nil
        // Parsing never gives this one read.
        case .block, .read:
            return foregroundRequired(action, broken: policy.error)
        case .ask:
            // The NUL keeps this key apart from every bundle id.
            return askOnce(
                "\u{0}foreground",
                title: "Let the agent take over the screen?",
                detail: "To \(action), it needs to bring a window to the front. Your Computer Use policy asks first. "
                    + "Allowing it lasts until this agent session ends.",
                refusal: "error: foreground_required: the user declined to let the agent take over the screen to \(action); "
                    + "nothing was done. Keep to actions that work in the background, or ask the user to do this step")
        }
    }

    static func foregroundRequired(_ action: String, broken: String?) -> String {
        let why = broken.map { "\($0), which keeps the agent in the background until it is fixed" }
            ?? "the user's Computer Use policy keeps the agent in the background (\"foreground\" is not \"allow\")"
        return "error: foreground_required: to \(action) the agent would have to take the foreground window or the real pointer, "
            + "and \(why); nothing was done. Use an action that works in the background (an element_id click, set_value, "
            + "the browser_* tools), or ask the user to do this step or change the rule"
    }

    /// Seconds an approval prompt waits before counting as a refusal.
    static let promptTimeout: TimeInterval = 120

    private static func confirm(title: String, detail: String) -> Bool {
        DispatchQueue.main.sync {
            NSApp.activate(ignoringOtherApps: true)
            let alert = NSAlert()
            alert.messageText = title
            alert.informativeText = detail
            alert.addButton(withTitle: "Allow")
            alert.addButton(withTitle: "Don't Allow")
            // An unanswered prompt counts as "no" rather than stalling the server.
            let timer = Timer(timeInterval: promptTimeout, repeats: false) { _ in NSApp.abortModal() }
            RunLoop.main.add(timer, forMode: .modalPanel)
            defer { timer.invalidate() }
            return alert.runModal() == .alertFirstButtonReturn
        }
    }
}
