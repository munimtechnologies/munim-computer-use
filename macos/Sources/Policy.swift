import AppKit
import Foundation

// The user's Computer Use policy: which apps and sites the agent may use.
//
// A JSON file — COMPUTER_USE_POLICY if set, else policy.json in the support
// directory — shaped like
//
//   { "apps":  { "Keychain Access": "block", "com.apple.MobileSMS": "ask" },
//     "sites": { "bank.example": "block", "mail.google.com": "ask", "*": "allow" } }
//
// "foreground" (one rule, not a map) says whether the agent may take the
// screen from the user: bring an app to the front or raise a Chrome tab's
// window. Under block those calls refuse with foreground_required and work that
// runs in the background still goes ahead; a tool argument cannot override it.
//
// Each rule is allow, ask (the user approves once per server process) or
// block. Apps match their name or bundle id exactly, ignoring case; sites match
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
            guard let text = value as? String,
                  let rule = PolicyRule(rawValue: text.trimmingCharacters(in: .whitespaces).lowercased())
            else { return .failure("\"foreground\" must be \"allow\", \"ask\" or \"block\"") }
            policy.foreground = rule
        }
        if let value = object["evaluate"], !(value is NSNull) {
            // No ask: a prompt cannot show the user what the code will do.
            guard let text = value as? String,
                  let rule = PolicyRule(rawValue: text.trimmingCharacters(in: .whitespaces).lowercased()),
                  rule != .ask
            else { return .failure("\"evaluate\" must be \"allow\" or \"block\"") }
            policy.evaluate = rule
        }
        for key in ["apps", "sites"] {
            guard let value = object[key], !(value is NSNull) else { continue }
            guard let map = value as? [String: Any] else {
                return .failure("\"\(key)\" must be an object of pattern → rule")
            }
            var rules: [(pattern: String, rule: PolicyRule)] = []
            for (pattern, raw) in map {
                guard let text = raw as? String,
                      let rule = PolicyRule(rawValue: text.trimmingCharacters(in: .whitespaces).lowercased())
                else {
                    return .failure("\"\(key)\".\"\(pattern)\" must be \"allow\", \"ask\" or \"block\"")
                }
                rules.append((pattern.trimmingCharacters(in: .whitespaces).lowercased(), rule))
            }
            if key == "apps" { policy.apps = rules } else { policy.sites = rules }
        }
        return .success(policy)
    }

    /// The rule for an app, matched on its name or bundle id.
    func appRule(name: String, id: String) -> PolicyRule {
        if error != nil { return .block }
        let name = name.lowercased(), id = id.lowercased()
        if let exact = apps.first(where: { $0.pattern != "*" && ($0.pattern == name || $0.pattern == id) }) {
            return exact.rule
        }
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
    private static var approved: Set<String> = []

    static var path: String? {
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
        let attributes = path.flatMap { try? FileManager.default.attributesOfItem(atPath: $0) }
        let stamp = attributes.map {
            (($0[.modificationDate] as? Date) ?? .distantPast, ($0[.size] as? NSNumber)?.intValue ?? 0)
        }
        if path == cachedPath, stamp?.0 == cachedStamp?.0, stamp?.1 == cachedStamp?.1 { return cached }
        var policy = Policy()
        if let path, stamp != nil {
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
        cached = policy
        return policy
    }

    /// nil when browser_evaluate may run; otherwise the refusal.
    static func checkEvaluate() -> String? {
        let policy = current()
        if let error = policy.error { return "error: \(error) — fix it before using the browser" }
        if policy.evaluateAllowed { return nil }
        return "error: browser_evaluate is off. The user can turn it on by setting \"evaluate\": \"allow\" in policy.json (\(path ?? "policy.json")); site rules still apply."
    }

    /// Whether the app may be read without asking: allowed outright, or already
    /// approved this session. For listings, which must not put up prompts.
    static func quietlyAllowed(name: String, id: String) -> Bool {
        let policy = current()
        guard policy.hasAppRules else { return true }
        if policy.error != nil { return false }
        switch policy.appRule(name: name, id: id) {
        case .allow: return true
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
        return current().appRule(name: name, id: id) == .ask ? "the user's rules ask before it is used" : "blocked by the user's rules"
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

    /// nil when the app may be used; otherwise the error line for the model.
    static func checkApp(_ app: NSRunningApplication) -> String? {
        let name = app.localizedName ?? "this app"
        return checkApp(name: name, id: app.bundleIdentifier ?? name)
    }

    /// The same check by name and bundle id, for an app that is not running
    /// yet (launch_app).
    static func checkApp(name: String, id: String) -> String? {
        let policy = current()
        guard policy.hasAppRules else { return nil }
        if let error = policy.error { return "error: \(error) — fix it before using apps" }
        switch policy.appRule(name: name, id: id) {
        case .allow:
            return nil
        case .block:
            return "error: \(name) is blocked by the user's Computer Use policy — do not try to reach it another way"
        case .ask:
            let key = id.lowercased()
            lock.lock()
            let known = approved.contains(key)
            lock.unlock()
            if known { return nil }
            guard confirm(
                title: "Let the agent use \(name)?",
                detail: "Your Computer Use policy asks before the agent reads or controls this app. "
                    + "Allowing it lasts until this agent session ends.")
            else { return "error: the user declined to let the agent use \(name)" }
            lock.lock()
            approved.insert(key)
            lock.unlock()
            return nil
        }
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
        case .block:
            return foregroundRequired(action, broken: policy.error)
        case .ask:
            let key = "\u{0}foreground"
            lock.lock()
            let known = approved.contains(key)
            lock.unlock()
            if known { return nil }
            guard confirm(
                title: "Let the agent take over the screen?",
                detail: "To \(action), it needs to bring a window to the front. Your Computer Use policy asks first. "
                    + "Allowing it lasts until this agent session ends.")
            else {
                return "error: foreground_required: the user declined to let the agent take over the screen to \(action); "
                    + "nothing was done. Keep to actions that work in the background, or ask the user to do this step"
            }
            lock.lock()
            approved.insert(key)
            lock.unlock()
            return nil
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
