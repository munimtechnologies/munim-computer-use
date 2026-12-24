import AppKit
import ApplicationServices

// Desktop tools added in 0.19: wait_for, perform_action, invoke_menu,
// list_windows, set_window and quit_app. Same names, arguments and wording as
// the Rust server's versions.

// MARK: - wait_for

/// How many elements a filtered get_app_state reported, from its filter line.
func filteredMatchCount(_ out: String) -> Int? {
    guard let range = out.range(of: #"— (\d+) matching element"#, options: .regularExpression) else { return nil }
    let digits = out[range].filter(\.isNumber)
    return Int(digits)
}

/// What return_state reads after a wait_for. The wait reads the app in its own
/// way, which must not undo how the last get_app_state read the same app (#124):
/// those arguments stay, with the wait's own max_depth and offscreen on top.
/// Only window is dropped, because the match can be in another window.
func argsAfterWait(before: [String: Any]?, wait: [String: Any]?, given: [String: Any]) -> [String: Any]? {
    guard var kept = before, let app = wait?["app"] as? String, kept["app"] as? String == app else { return wait }
    kept["window"] = nil
    return kept.merging(given) { _, new in new }
}

func toolWaitFor(_ args: [String: Any]) -> String {
    guard let app = args["app"] as? String else { return "error: missing required argument 'app'" }
    guard let query = (args["query"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), !query.isEmpty else {
        return "error: missing required argument 'query'"
    }
    let state = ((args["state"] as? String) ?? "appear").lowercased()
    guard state == "appear" || state == "gone" else { return "error: state must be appear or gone" }
    var timeout = 5000
    if let raw = args["timeout_ms"], !(raw is NSNull) {
        guard let value = raw as? Int, (0...30000).contains(value) else {
            return "error: timeout_ms must be an integer from 0 to 30000"
        }
        timeout = value
    }
    let name = resolveApp(app)?.app.localizedName ?? app
    let given = args.filter { ["max_depth", "offscreen"].contains($0.key) && !($0.value is NSNull) }
    let reading = given.merging(["app": app, "query": query]) { _, new in new }
    let before = lastAppStateArgs
    let started = Date()
    while true {
        if UserStop.shared.isStopped { return UserStop.refusal }
        let out = toolGetAppState(reading)
        if out.hasPrefix("error:") { return out }
        lastAppStateArgs = argsAfterWait(before: before, wait: lastAppStateArgs, given: given)
        let count = filteredMatchCount(out) ?? 0
        let elapsed = Int(Date().timeIntervalSince(started) * 1000)
        if state == "appear", count > 0 {
            return "appeared after \(elapsed) ms (\(count) matching) — these ids replace every earlier id\n" + out
        }
        if state == "gone", count == 0 {
            return "gone after \(elapsed) ms — nothing in \(name) matches \"\(query)\" any more"
        }
        if elapsed >= timeout {
            if state == "appear" {
                return "error: timed out after \(elapsed) ms waiting for \"\(query)\" to appear in \(name) — nothing matched"
                    + (out.contains("off-screen elements were not searched")
                        ? " on screen; pass offscreen: true to search content scrolled out of view too" : "")
            }
            return "error: timed out after \(elapsed) ms waiting for \"\(query)\" to go from \(name); still there:\n" + out
        }
        usleep(useconds_t(min(200, max(timeout - elapsed, 10)) * 1000))
    }
}

// MARK: - perform_action

/// Portable action names → the accessibility action that runs them directly.
let directActions: [String: String] = [
    "press": kAXPressAction as String,
    "show_menu": kAXShowMenuAction as String,
    "increment": kAXIncrementAction as String,
    "decrement": kAXDecrementAction as String,
    "confirm": kAXConfirmAction as String,
    "cancel": kAXCancelAction as String,
    "raise": kAXRaiseAction as String,
    "scroll_into_view": "AXScrollToVisible",
]

func axSettable(_ element: AXUIElement, _ attribute: String) -> Bool {
    var settable: DarwinBoolean = false
    return AXUIElementIsAttributeSettable(element, attribute as CFString, &settable) == .success && settable.boolValue
}

/// Which portable actions an element supports, in the schema's order.
func supportedActions(_ element: AXUIElement) -> [String] {
    let actions = Set(axActions(element))
    let role = axString(element, kAXRoleAttribute as String) ?? ""
    var names: [String] = []
    for name in ["press", "show_menu", "increment", "decrement", "expand", "collapse", "toggle", "select",
                 "scroll_into_view", "confirm", "cancel", "raise"] {
        switch name {
        case "expand", "collapse":
            if axSettable(element, "AXExpanded") || axSettable(element, "AXDisclosing")
                || (role == "AXDisclosureTriangle" && actions.contains(kAXPressAction as String)) {
                names.append(name)
            }
        case "toggle":
            if ["AXCheckBox", "AXRadioButton", "AXSwitch", "AXToggle"].contains(role), actions.contains(kAXPressAction as String) {
                names.append(name)
            }
        case "select":
            if axSettable(element, kAXSelectedAttribute as String) { names.append(name) }
        default:
            if let action = directActions[name], actions.contains(action) { names.append(name) }
        }
    }
    return names
}

func toolPerformAction(_ args: [String: Any]) -> String {
    guard let id = args["element_id"] as? String else { return "error: missing required argument 'element_id'" }
    guard let action = (args["action"] as? String)?.lowercased() else { return "error: missing required argument 'action'" }
    let known = ["press", "show_menu", "increment", "decrement", "expand", "collapse", "toggle", "select",
                 "scroll_into_view", "confirm", "cancel", "raise"]
    guard known.contains(action) else { return "error: unknown action '\(action)' — use one of: \(known.joined(separator: ", "))" }
    if Registry.text(id) != nil {
        return "error: \(id) is text read by OCR, which has no accessibility actions — use click"
    }
    let element: AXUIElement
    switch Registry.fresh(id) {
    case .failure(let message): return message
    case .success(let fresh): element = fresh
    }
    let role = axString(element, kAXRoleAttribute as String) ?? "element"
    let label = axString(element, kAXTitleAttribute as String) ?? axString(element, kAXDescriptionAttribute as String) ?? ""
    let described = "\(id) (\(role)\(label.isEmpty ? "" : " \"\(truncate(label, 60))\""))"
    let unsupported = { () -> String in
        let supported = supportedActions(element)
        return "error: \(action) is not supported by \(described); it supports: "
            + (supported.isEmpty ? "none of these actions — use click" : supported.joined(separator: ", "))
    }
    let actions = Set(axActions(element))
    if let origin = axPoint(element, kAXPositionAttribute as String),
       let size = axSize(element, kAXSizeAttribute as String), size.width > 0, size.height > 0 {
        AgentCursor.shared.show(at: CGPoint(x: origin.x + size.width / 2, y: origin.y + size.height / 2))
    }
    func perform(_ name: String) -> String {
        let result = AXUIElementPerformAction(element, name as CFString)
        guard result == .success else { return "error: \(action) on \(described) failed (accessibility error \(result.rawValue))" }
        return "performed \(action) on \(described)"
    }
    switch action {
    case "expand", "collapse":
        let want = action == "expand"
        for attribute in ["AXExpanded", "AXDisclosing"] where axSettable(element, attribute) {
            let result = AXUIElementSetAttributeValue(element, attribute as CFString, want as CFBoolean)
            guard result == .success else { return "error: \(action) on \(described) failed (accessibility error \(result.rawValue))" }
            return "performed \(action) on \(described)"
        }
        if role == "AXDisclosureTriangle", actions.contains(kAXPressAction as String) {
            let open = (axCopy(element, kAXValueAttribute as String) as? NSNumber)?.intValue == 1
            if open == want { return "\(described) is already \(want ? "expanded" : "collapsed")" }
            return perform(kAXPressAction as String)
        }
        return unsupported()
    case "toggle":
        guard ["AXCheckBox", "AXRadioButton", "AXSwitch", "AXToggle"].contains(role),
              actions.contains(kAXPressAction as String) else { return unsupported() }
        let before = toggleValue(element)
        let out = perform(kAXPressAction as String)
        if out.hasPrefix("error:") { return out }
        guard let before else { return out }
        var after = before
        for _ in 0..<6 {
            usleep(80_000)
            after = toggleValue(element) ?? before
            if after != before { break }
        }
        let word = { (value: Int) -> String in value == 1 ? "on" : value == 2 ? "mixed" : "off" }
        if after == before { return "error: toggled \(described), but it did not change (still \(word(before)))" }
        return out + " — it is now \(word(after))"
    case "select":
        guard axSettable(element, kAXSelectedAttribute as String) else { return unsupported() }
        let result = AXUIElementSetAttributeValue(element, kAXSelectedAttribute as CFString, kCFBooleanTrue)
        guard result == .success else { return "error: select on \(described) failed (accessibility error \(result.rawValue))" }
        return "performed select on \(described)"
    case "press":
        // Blink accepts AXPress on web content and then does nothing with it.
        if isInWebContent(element) {
            return "error: \(described) is web content, which ignores its press action — use click"
        }
        fallthrough
    default:
        guard let name = directActions[action], actions.contains(name) else { return unsupported() }
        // The one action that brings a window forward (#126).
        if action == "raise", let refusal = PolicyStore.checkForeground("bring a window to the front") { return refusal }
        return perform(name)
    }
}

// MARK: - invoke_menu

/// A menu title as matched: case, surrounding space and a trailing ellipsis ignored.
func menuKey(_ title: String) -> String {
    var text = title.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    for suffix in ["…", "..."] where text.hasSuffix(suffix) {
        text = String(text.dropLast(suffix.count)).trimmingCharacters(in: .whitespaces)
    }
    return text
}

/// The items one level down: a menu bar's titles, or what a menu bar item or
/// submenu item holds (through its AXMenu child, read without opening it).
func menuEntries(_ element: AXUIElement) -> [(title: String, element: AXUIElement)] {
    var out: [(String, AXUIElement)] = []
    for child in axChildren(element) {
        let role = axString(child, kAXRoleAttribute as String)
        if role == "AXMenu" {
            out += menuEntries(child)
            continue
        }
        guard role == "AXMenuBarItem" || role == "AXMenuItem",
              let title = axString(child, kAXTitleAttribute as String), !title.isEmpty else { continue }
        out.append((title, child))
    }
    return out
}

func toolInvokeMenu(_ args: [String: Any]) -> String {
    guard let query = args["app"] as? String else { return "error: missing required argument 'app'" }
    guard let raw = args["path"] as? [Any], (1...6).contains(raw.count),
          raw.allSatisfy({ ($0 as? String)?.trimmingCharacters(in: .whitespaces).isEmpty == false }) else {
        return "error: path must be a list of 1 to 6 menu titles, such as [\"File\", \"Export…\"]"
    }
    let path = raw.compactMap { $0 as? String }
    guard let resolved = resolveApp(query) else { return "error: no running app matching \(query)" }
    if let refusal = PolicyStore.checkApp(resolved.app) { return refusal }
    let name = resolved.app.localizedName ?? query
    let ax = AXUIElementCreateApplication(resolved.app.processIdentifier)
    guard let bar = axElement(ax, kAXMenuBarAttribute as String) else {
        return "error: \(name) exposes no menu bar to accessibility — use press_key with the shortcut"
    }
    var level = bar
    var trail: [String] = []
    for (index, wanted) in path.enumerated() {
        var entries = menuEntries(level)
        // The Apple menu belongs to the system, not the app.
        if index == 0, !entries.isEmpty, entries[0].title == "Apple" { entries.removeFirst() }
        guard let match = entries.first(where: { menuKey($0.title) == menuKey(wanted) }) else {
            let under = trail.isEmpty ? "in \(name)'s menu bar" : "under \"\(trail.joined(separator: " → "))\""
            let there = entries.map(\.title).prefix(40).joined(separator: ", ")
            return "error: no menu item \"\(wanted)\" \(under); there: \(there.isEmpty ? "(nothing)" : there)"
        }
        trail.append(match.title)
        if index < path.count - 1 {
            level = match.element
            continue
        }
        if !menuEntries(match.element).isEmpty {
            return "error: \"\(trail.joined(separator: " → "))\" is a submenu, not an item — add the item to choose to path; there: "
                + menuEntries(match.element).map(\.title).prefix(40).joined(separator: ", ")
        }
        // AppKit refreshes an item's enabled state only when its menu opens, so
        // a menu never opened can read as disabled while the command is
        // available. Pressing an item that really is disabled does nothing.
        let readDisabled = axBool(match.element, kAXEnabledAttribute as String) == false
        let result = AXUIElementPerformAction(match.element, kAXPressAction as CFString)
        guard result == .success else {
            return "error: could not choose \(trail.joined(separator: " → ")) (accessibility error \(result.rawValue))"
        }
        return "chose \(trail.joined(separator: " → ")) in \(name)"
            + (readDisabled ? " (its menu listed it as disabled, which may be out of date until the menu opens — check that it ran)" : "")
    }
    return "error: empty path"
}

// MARK: - list_windows / set_window

struct ListedWindow {
    let id: UInt32
    let app: NSRunningApplication
    let element: AXUIElement
    let title: String
    let frame: CGRect
    let minimized: Bool
    let front: Bool
}

/// AX windows of one app, with their CGWindowIDs.
func appWindows(_ app: NSRunningApplication) -> [ListedWindow] {
    let ax = AXUIElementCreateApplication(app.processIdentifier)
    AXUIElementSetMessagingTimeout(ax, 0.75)
    let windows = (axCopy(ax, kAXWindowsAttribute as String) as? [AXUIElement]) ?? []
    let focused = axElement(ax, kAXFocusedWindowAttribute as String)
    var out: [ListedWindow] = []
    for window in windows {
        guard let id = SkyLight.windowID(window),
              let origin = axPoint(window, kAXPositionAttribute as String),
              let size = axSize(window, kAXSizeAttribute as String), size.width > 0, size.height > 0 else { continue }
        let front = app.isActive && focused.map { CFEqual($0, window) } == true
        out.append(ListedWindow(
            id: id, app: app, element: window, title: axString(window, kAXTitleAttribute as String) ?? "",
            frame: CGRect(origin: origin, size: size),
            minimized: axBool(window, kAXMinimizedAttribute as String) == true, front: front))
    }
    return out
}

func windowLine(_ w: ListedWindow) -> String {
    var line = "w\(w.id) \(w.app.localizedName ?? "?") (pid \(w.app.processIdentifier)) \"\(truncate(w.title, 80))\" "
        + "at (\(Int(w.frame.minX)), \(Int(w.frame.minY))) \(Int(w.frame.width))×\(Int(w.frame.height))"
    if w.minimized { line += ", minimized" }
    if w.app.isHidden { line += ", hidden" }
    if w.front { line += ", front" }
    return line
}

func toolListWindows(_ args: [String: Any]) -> String {
    var apps: [NSRunningApplication]
    if let raw = args["app"], !(raw is NSNull), !(raw is String) { return "error: app must be a string" }
    let query = args["app"] as? String
    if let query {
        guard let resolved = resolveApp(query) else { return "error: no running app matching \(query)" }
        if let refusal = PolicyStore.checkApp(resolved.app) { return refusal }
        apps = [resolved.app]
    } else {
        apps = NSWorkspace.shared.runningApplications.filter { $0.activationPolicy == .regular }
    }
    var lines: [String] = []
    var leftOut = 0
    for app in apps {
        let name = app.localizedName ?? "?"
        if query == nil, !PolicyStore.quietlyAllowed(name: name, id: app.bundleIdentifier ?? name) {
            leftOut += 1
            continue
        }
        lines += appWindows(app).map(windowLine)
    }
    var out = lines.isEmpty ? "(no windows)" : lines.joined(separator: "\n")
    if leftOut > 0 {
        out += "\n(\(leftOut) app\(leftOut == 1 ? "" : "s") left out: the user's rules block them or ask first)"
    }
    return out
}

/// The window with this CGWindowID, from its owner's accessibility windows.
func findWindow(_ id: UInt32) -> ListedWindow? {
    let info = CGWindowListCopyWindowInfo([.optionIncludingWindow], CGWindowID(id)) as? [[String: Any]] ?? []
    let owner = (info.first?[kCGWindowOwnerPID as String] as? Int).map { pid_t($0) }
    let candidates = owner.flatMap { NSRunningApplication(processIdentifier: $0) }.map { [$0] }
        ?? NSWorkspace.shared.runningApplications.filter { $0.activationPolicy == .regular }
    for app in candidates {
        if let match = appWindows(app).first(where: { $0.id == id }) { return match }
    }
    return nil
}

/// Frames windows had before set_window maximized them, so normal can put
/// them back. (The green button would make the window full screen instead.)
var framesBeforeMaximize: [UInt32: CGRect] = [:]

func numberArg(_ args: [String: Any], _ key: String) -> Result<Double?, String> {
    guard let raw = args[key], !(raw is NSNull) else { return .success(nil) }
    guard let value = (raw as? NSNumber)?.doubleValue, value.isFinite else {
        return .failure("error: \(key) must be a number")
    }
    return .success(value)
}

func toolSetWindow(_ args: [String: Any]) -> String {
    guard let rawId = args["window_id"] as? Int, rawId > 0, rawId <= Int(UInt32.max) else {
        return "error: missing required argument 'window_id' (from list_windows)"
    }
    var values: [String: Double] = [:]
    for key in ["x", "y", "width", "height"] {
        switch numberArg(args, key) {
        case .failure(let message): return message
        case .success(let value): if let value { values[key] = value }
        }
    }
    let state = (args["state"] as? String)?.lowercased()
    if let state, !["normal", "minimize", "maximize", "close"].contains(state) {
        return "error: state must be normal, minimize, maximize or close"
    }
    if (values["x"] == nil) != (values["y"] == nil) { return "error: give x and y together" }
    if (values["width"] == nil) != (values["height"] == nil) { return "error: give width and height together" }
    if let w = values["width"], let h = values["height"], w < 1 || h < 1 { return "error: width and height must be positive" }
    if values.isEmpty, state == nil { return "error: give x and y, width and height, or state" }
    guard let window = findWindow(UInt32(rawId)) else {
        return "error: no window w\(rawId) — call list_windows for current ids"
    }
    let app = window.app
    if let refusal = PolicyStore.checkApp(app) { return refusal }
    let element = window.element
    let label = "w\(rawId) (\(app.localizedName ?? "?") \"\(truncate(window.title, 60))\")"

    func press(_ buttonAttribute: String) -> Bool {
        guard let button = axElement(element, buttonAttribute) else { return false }
        return AXUIElementPerformAction(button, kAXPressAction as CFString) == .success
    }
    func screenVisibleFrame() -> CGRect? {
        // Quartz (top-left) coordinates of the visible frame of the window's screen.
        guard let primary = NSScreen.screens.first(where: { $0.frame.origin == .zero }) ?? NSScreen.screens.first
        else { return nil }
        let center = CGPoint(x: window.frame.midX, y: window.frame.midY)
        for screen in NSScreen.screens {
            let f = screen.frame
            let quartz = CGRect(x: f.minX, y: primary.frame.maxY - f.maxY, width: f.width, height: f.height)
            if quartz.contains(center) {
                let v = screen.visibleFrame
                return CGRect(x: v.minX, y: primary.frame.maxY - v.maxY, width: v.width, height: v.height)
            }
        }
        return nil
    }
    func setFrame(_ frame: CGRect) {
        var point = frame.origin
        var size = frame.size
        if let value = AXValueCreate(.cgPoint, &point) {
            AXUIElementSetAttributeValue(element, kAXPositionAttribute as CFString, value)
        }
        if let value = AXValueCreate(.cgSize, &size) {
            AXUIElementSetAttributeValue(element, kAXSizeAttribute as CFString, value)
        }
    }
    func zoomed() -> Bool {
        guard let visible = screenVisibleFrame(),
              let origin = axPoint(element, kAXPositionAttribute as String),
              let size = axSize(element, kAXSizeAttribute as String) else { return false }
        return abs(origin.x - visible.minX) < 4 && abs(origin.y - visible.minY) < 4
            && abs(size.width - visible.width) < 8 && abs(size.height - visible.height) < 8
    }

    switch state {
    case "close":
        guard press(kAXCloseButtonAttribute as String) else {
            return "error: \(label) has no close button that accessibility can press"
        }
        for _ in 0..<10 {
            usleep(100_000)
            if findWindow(UInt32(rawId)) == nil { return "closed \(label)" }
        }
        return "asked \(label) to close; it is still open (it may be asking to save) — look at it with get_app_state"
    case "minimize":
        AXUIElementSetAttributeValue(element, kAXMinimizedAttribute as CFString, kCFBooleanTrue)
    case "normal":
        if window.minimized {
            AXUIElementSetAttributeValue(element, kAXMinimizedAttribute as CFString, kCFBooleanFalse)
            usleep(300_000)
        }
        if zoomed(), let previous = framesBeforeMaximize.removeValue(forKey: UInt32(rawId)) { setFrame(previous) }
    case "maximize":
        if window.minimized {
            AXUIElementSetAttributeValue(element, kAXMinimizedAttribute as CFString, kCFBooleanFalse)
            usleep(300_000)
        }
        if !zoomed() {
            guard let visible = screenVisibleFrame() else { return "error: could not tell which screen \(label) is on" }
            if let origin = axPoint(element, kAXPositionAttribute as String), let size = axSize(element, kAXSizeAttribute as String) {
                framesBeforeMaximize[UInt32(rawId)] = CGRect(origin: origin, size: size)
            }
            setFrame(visible)
        }
    default:
        break
    }
    if let x = values["x"], let y = values["y"] {
        var point = CGPoint(x: x, y: y)
        if let value = AXValueCreate(.cgPoint, &point) {
            AXUIElementSetAttributeValue(element, kAXPositionAttribute as CFString, value)
        }
    }
    if let w = values["width"], let h = values["height"] {
        var size = CGSize(width: w, height: h)
        if let value = AXValueCreate(.cgSize, &size) {
            AXUIElementSetAttributeValue(element, kAXSizeAttribute as CFString, value)
        }
    }
    usleep(state == nil ? 80_000 : 350_000)
    guard let now = findWindow(UInt32(rawId)) else { return "\(label) is gone" }
    var out = "\(label) is now at (\(Int(now.frame.minX)), \(Int(now.frame.minY))) \(Int(now.frame.width))×\(Int(now.frame.height))"
    if now.minimized { out += ", minimized" }
    if state == "maximize" || (state == nil && zoomed()) { out += zoomed() ? ", maximized" : "" }
    if let w = values["width"], let h = values["height"],
       abs(now.frame.width - w) > 2 || abs(now.frame.height - h) > 2, !now.minimized {
        out += " (the app limits its size, so it did not take exactly \(Int(w))×\(Int(h)))"
    }
    return out
}

// MARK: - quit_app

/// The process's parent, from the kernel.
func parentPid(of pid: pid_t) -> pid_t? {
    var info = kinfo_proc()
    var size = MemoryLayout<kinfo_proc>.stride
    var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid]
    guard sysctl(&mib, 4, &info, &size, nil, 0) == 0, size > 0 else { return nil }
    let parent = info.kp_eproc.e_ppid
    return parent > 1 ? parent : nil
}

/// Apps quit_app never quits: the desktop itself.
let protectedBundleIds: Set<String> = [
    "com.apple.finder", "com.apple.dock", "com.apple.loginwindow", "com.apple.systemuiserver",
    "com.apple.windowmanager", "com.apple.controlcenter", "com.apple.notificationcenterui",
    "com.apple.windowserver", "com.apple.spotlight",
]

func toolQuitApp(_ args: [String: Any]) -> String {
    guard let query = args["app"] as? String else { return "error: missing required argument 'app'" }
    let force = (args["force"] as? Bool) ?? false
    guard let resolved = resolveApp(query) else { return "error: no running app matching \(query)" }
    let app = resolved.app
    let name = app.localizedName ?? query
    let pid = app.processIdentifier
    if pid == getpid() { return "error: quit_app will not quit this server" }
    var ancestor = parentPid(of: getpid())
    var hops = 0
    while let current = ancestor, hops < 32 {
        if current == pid {
            return "error: \(name) runs the agent (this server is its child), so quit_app will not quit it"
        }
        ancestor = parentPid(of: current)
        hops += 1
    }
    if protectedBundleIds.contains((app.bundleIdentifier ?? "").lowercased()) {
        return "error: \(name) is part of the desktop, so quit_app will not quit it"
    }
    if let refusal = PolicyStore.checkApp(app) { return refusal }
    _ = DispatchQueue.main.sync { app.terminate() }
    for _ in 0..<30 {
        if app.isTerminated { return "quit \(name)" }
        usleep(100_000)
    }
    guard force else {
        return "asked \(name) to quit; it is still running (it may be asking to save changes) — answer its dialog, "
            + "or pass force: true to end it without saving"
    }
    _ = DispatchQueue.main.sync { app.forceTerminate() }
    for _ in 0..<20 {
        if app.isTerminated { return "ended \(name) without saving (it did not quit within 3 s)" }
        usleep(100_000)
    }
    return "error: \(name) is still running after a forced quit"
}
