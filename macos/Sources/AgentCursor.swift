import AppKit
import CryptoKit
import Foundation
import Security

// The agent's own pointer.
//
// Desktop control should never fight the person sitting at the machine for
// their mouse, so clicks go straight to a window (see `backgroundClick`) and
// the system cursor is left alone. That leaves nothing on screen to show where
// the agent is working, which is unnerving to watch — so we draw our own
// pointer instead.
//
// AppKit needs a real application bundle to put a window up: a bare executable
// started with `Process` never finishes launching, so the overlay stays
// invisible and silent. The pointer therefore lives in a minimal
// `MunimAgentCursor.app`. Preferred launch is `NSWorkspace` (registers with
// Launch Services); if that fails we fall back to `Process` aimed at the
// bundled executable, which still gets a real `Bundle.main`. Move/hide
// commands ride a Unix socket:
//
//     {"x": 400, "y": 260}              move (screen coordinates, top-left origin)
//     {"x": 400, "y": 260, "press": true}  move (no click ring)
//     {"hide": true}                    fade out until the next move
//
// Fade is driven by Computer Use tool activity (see noteDesktopTool*),
// not a wall-clock idle after the last move. The overlay stays up across
// mid-task pauses; it fades once desktop tools/call traffic stops.
//
// The look is the soft translucent bubble (lavender glow, rounded
// arrow, spring follow with tilt/squash, idle breathe) — never a
// system-style pointer. No click ring and no settle wobble.

// Named by the identity (see Identity.swift) so an embedding app's overlay has
// its own bundle id and does not share Launch Services state with a standalone
// install. The defaults must not change: TCC keys on the bundle id.
private var overlayAppName: String { Identity.current.agentCursorName + ".app" }
private var overlayExecutableName: String { Identity.current.agentCursorName }
private var overlayBundleIdentifier: String { Identity.current.agentCursorBundleId }

/// Client side: owns the overlay process and speaks to it.
final class AgentCursor {
    static let shared = AgentCursor()

    private var connection: FileHandle?
    private var listenerSource: DispatchSourceRead?
    private var listenerFD: Int32 = -1
    private var socketPath: String?
    private var pending: [[String: Any]] = []
    private var process: Process?
    private let lock = NSLock()
    /// Last Quartz point we told the overlay to visit — used to time clicks
    /// so the real action waits for the spring animation to land.
    private var lastPoint: CGPoint?
    /// Bumped to cancel a pending post-task fade when another tools/call starts.
    private var taskHideGeneration: UInt64 = 0
    private static var desktopToolDepth: Int = 0
    private var taskHideWork: DispatchWorkItem?
    /// Caption for the next move (point_at); cleared once sent.
    private var pendingLabel: String?
    /// point_at keeps the pointer up at least until this moment.
    private var holdUntil: Date?
    /// Bumped on each `ensureRunning` so a prior attempt's timeout cannot tear
    /// down a later startup on the same socket path.
    private var startupGeneration: UInt64 = 0

    /// Show the agent pointer at a screen point, starting the overlay if needed.
    ///
    /// Failures are deliberately silent toward the tool caller: the overlay is
    /// a courtesy, and a missing pointer must never turn a working click into a
    /// failed tool call. Launch problems still go to stderr so they are
    /// diagnosable without poisoning the MCP response.
    ///
    /// Blocks until the spring follow would have settled on `point`, so callers
    /// that click afterward land in sync with the visible pointer.
    func show(at point: CGPoint) {
        guard agentCursorEnabled else { return }
        moveAndWait(to: point, press: false)
    }

    /// Move the agent pointer to a screen point, waiting for the animation.
    func press(at point: CGPoint) {
        guard agentCursorEnabled else { return }
        moveAndWait(to: point, press: true)
    }

    /// Point at a spot for the user (point_at): move there with an optional
    /// caption and keep the pointer up for `seconds` even if no tool follows.
    /// Returns false when the pointer is off or the overlay could not start.
    @discardableResult
    func point(at point: CGPoint, label: String?, seconds: TimeInterval) -> Bool {
        guard agentCursorEnabled else { return false }
        lock.lock()
        pendingLabel = label ?? ""
        holdUntil = Date().addingTimeInterval(seconds)
        lock.unlock()
        moveAndWait(to: point, press: false)
        lock.lock()
        defer { lock.unlock() }
        return connection != nil || listenerFD >= 0
    }

    /// Non-blocking hop for mid-drag visuals (must not sleep while a button is down).
    func glide(at point: CGPoint) {
        guard agentCursorEnabled else { return }
        moveNoWait(to: point)
    }

    func hide() {
        lock.lock()
        defer { lock.unlock() }
        taskHideGeneration += 1
        taskHideWork?.cancel()
        taskHideWork = nil
        lastPoint = nil
        holdUntil = nil
        guard connection != nil || listenerFD >= 0 else { return }
        sendLocked(["hide": true])
    }

    /// A Computer Use `tools/call` is starting — keep the pointer up.
    func noteDesktopToolStarted() {
        guard agentCursorEnabled else { return }
        lock.lock()
        defer { lock.unlock() }
        let depth = Self.desktopToolDepth
        Self.desktopToolDepth = depth + 1
        guard depth == 0 else { return }
        taskHideGeneration += 1
        taskHideWork?.cancel()
        taskHideWork = nil
    }

    /// A Computer Use `tools/call` finished. If nothing else starts soon, the
    /// task is done and the pointer should fade — not N seconds after the last
    /// pixel move while the agent is still working.
    func noteDesktopToolFinished() {
        guard agentCursorEnabled else { return }
        lock.lock()
        defer { lock.unlock() }
        guard Self.desktopToolDepth > 0 else { return }
        Self.desktopToolDepth -= 1
        guard Self.desktopToolDepth == 0 else { return }
        // Only schedule if the pointer was actually used for this task.
        guard lastPoint != nil else { return }
        taskHideGeneration += 1
        let generation = taskHideGeneration
        taskHideWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.lock.lock()
            let shouldHide = self.taskHideGeneration == generation
            self.lock.unlock()
            if shouldHide { self.hide() }
        }
        taskHideWork = work
        var delay = Self.taskFadeGraceSeconds()
        if let holdUntil { delay = max(delay, holdUntil.timeIntervalSinceNow) }
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + delay, execute: work)
    }

    /// Brief grace so a follow-up tool in the same turn cancels before fade.
    /// Override with `COMPUTER_USE_AGENT_CURSOR_TASK_FADE_SECS`.
    private static func taskFadeGraceSeconds() -> TimeInterval {
        if let raw = Identity.current.tunable("AGENT_CURSOR_TASK_FADE_SECS"),
           let value = Double(raw.trimmingCharacters(in: .whitespacesAndNewlines)),
           value.isFinite, value >= 0, value < 3600
        {
            return value
        }
        // Long enough to absorb normal model latency between chained desktop
        // tools; short enough that the pointer does not linger after the turn.
        return 8.0
    }

    private func moveAndWait(to point: CGPoint, press: Bool) {
        guard Self.isRepresentableScreenPoint(point) else { return }
        let wait: useconds_t
        var needsStartupSlack = false
        lock.lock()
        wait = travelWaitMicros(to: point)
        let flight = PointerSpeed.current.flightSeconds(
            distance: lastPoint.map { Double(hypot(point.x - $0.x, point.y - $0.y)) })
        ensureRunning()
        needsStartupSlack = connection == nil && PointerSpeed.current != .fastest
        // If the overlay could not start, drop the event instead of queuing
        // forever and growing `pending` for the lifetime of the MCP server.
        if connection != nil || listenerFD >= 0 {
            var message: [String: Any] = ["x": Int(point.x), "y": Int(point.y), "ms": Int(flight * 1000)]
            if press { message["press"] = true }
            if let label = pendingLabel { message["label"] = label }
            pendingLabel = nil
            sendLocked(message)
            lastPoint = point
        }
        lock.unlock()

        var total = wait
        if needsStartupSlack { total += 220_000 }
        if total > 0 { usleep(total) }
    }

    private func moveNoWait(to point: CGPoint) {
        guard Self.isRepresentableScreenPoint(point) else { return }
        lock.lock()
        let flight = PointerSpeed.current.flightSeconds(
            distance: lastPoint.map { Double(hypot(point.x - $0.x, point.y - $0.y)) })
        ensureRunning()
        if connection != nil || listenerFD >= 0 {
            sendLocked(["x": Int(point.x), "y": Int(point.y), "ms": Int(flight * 1000)])
            lastPoint = point
        }
        lock.unlock()
    }

    /// Overlay messages use `Int` coordinates — reject non-finite / out-of-range
    /// values so `Int(point.x)` cannot trap the MCP process.
    private static func isRepresentableScreenPoint(_ point: CGPoint) -> Bool {
        let x = Double(point.x)
        let y = Double(point.y)
        guard x.isFinite, y.isFinite else { return false }
        // `Double(Int.max)` is not exact, so an inclusive `<= Double(Int.max)`
        // bound can still accept values that trap on `Int(...)`. Require the
        // truncated coordinate to round-trip through `Int(exactly:)`.
        let ix = x.rounded(.towardZero)
        let iy = y.rounded(.towardZero)
        return Int(exactly: ix) != nil && Int(exactly: iy) != nil
    }

    /// How long the action waits for the pointer, per `PointerSpeed`. The
    /// overlay flies for `PointerSpeed.flightSeconds`, sent with each move.
    private func travelWaitMicros(to point: CGPoint) -> useconds_t {
        let distance = lastPoint.map { hypot(point.x - $0.x, point.y - $0.y) }
        return useconds_t(PointerSpeed.current.waitSeconds(distance: distance.map(Double.init)) * 1_000_000)
    }

    private func ensureRunning() {
        if connection != nil { return }
        if listenerFD >= 0 { return }

        guard let appURL = OverlayBundle.ensureApp() else {
            fputs("munim-computer-use: agent cursor: could not materialise MunimAgentCursor.app\n", stderr)
            pending.removeAll()
            return
        }

        // sockaddr_un.sun_path is only 104 bytes on macOS; NSTemporaryDirectory()
        // under /var/folders/... plus a UUID blows past that and bind() fails,
        // which is why the overlay never started from the MCP server.
        let path = "/tmp/cuac-\(getpid()).sock"
        startupGeneration &+= 1
        let generation = startupGeneration
        guard startListening(at: path) else {
            fputs("munim-computer-use: agent cursor: could not listen on \(path)\n", stderr)
            pending.removeAll()
            return
        }
        socketPath = path

        let executable = appURL
            .appendingPathComponent("Contents", isDirectory: true)
            .appendingPathComponent("MacOS", isDirectory: true)
            .appendingPathComponent(overlayExecutableName)

        // Fresh copies need an LS registration before openApplication will
        // resolve the bundle; without this the completion returns an error and
        // the pointer never appears after a rebuild.
        LSRegisterURL(appURL as CFURL, true)

        let configuration = NSWorkspace.OpenConfiguration()
        configuration.arguments = ["cursor-overlay", "--socket", path]
        configuration.activates = false
        configuration.addsToRecentItems = false
        configuration.createsNewApplicationInstance = true

        NSWorkspace.shared.openApplication(at: appURL, configuration: configuration) { [weak self] _, error in
            guard let self else { return }
            if let error {
                fputs(
                    "munim-computer-use: agent cursor: NSWorkspace open failed (\(error.localizedDescription)); falling back to Process\n",
                    stderr
                )
                self.lock.lock()
                self.launchViaProcess(executable: executable, socketPath: path)
                self.lock.unlock()
            }
        }

        // If NSWorkspace is slow or silent, arm a Process fallback shortly.
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.8) { [weak self] in
            guard let self else { return }
            self.lock.lock()
            defer { self.lock.unlock() }
            if self.connection == nil, self.process?.isRunning != true,
               self.socketPath == path, self.startupGeneration == generation
            {
                fputs("munim-computer-use: agent cursor: NSWorkspace timed out; falling back to Process\n", stderr)
                self.launchViaProcess(executable: executable, socketPath: path)
            }
        }

        // If nothing connects, tear down the listener so later show/press retries
        // startup instead of queuing forever into a dead socket.
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 5.0) { [weak self] in
            guard let self else { return }
            self.lock.lock()
            defer { self.lock.unlock() }
            if self.connection == nil, self.socketPath == path, self.startupGeneration == generation {
                fputs("munim-computer-use: agent cursor: overlay never connected; resetting\n", stderr)
                self.tearDownLocked()
            }
        }
    }

    private func launchViaProcess(executable: URL, socketPath: String) {
        if process?.isRunning == true { return }
        if connection != nil { return }
        let child = Process()
        child.executableURL = executable
        child.arguments = ["cursor-overlay", "--socket", socketPath]
        child.standardInput = FileHandle.nullDevice
        child.standardOutput = FileHandle.nullDevice
        child.standardError = FileHandle.nullDevice
        do {
            try child.run()
            process = child
        } catch {
            fputs("munim-computer-use: agent cursor: Process launch failed (\(error.localizedDescription))\n", stderr)
            tearDownLocked()
        }
    }

    private func sendLocked(_ message: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: message) else { return }
        var line = data
        line.append(0x0A)
        if let connection {
            // The overlay may have been killed by the user; a broken pipe raises
            // here, which we swallow and retry on the next call.
            do {
                try connection.write(contentsOf: line)
            } catch {
                tearDownLocked()
            }
            return
        }
        pending.append(message)
    }

    private func startListening(at path: String) -> Bool {
        unlink(path)
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return false }

        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = path.utf8CString
        guard pathBytes.count <= MemoryLayout.size(ofValue: address.sun_path) else {
            close(fd)
            return false
        }
        withUnsafeMutablePointer(to: &address.sun_path) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: pathBytes.count) { dest in
                for (index, byte) in pathBytes.enumerated() {
                    dest[index] = byte
                }
            }
        }

        let bindResult = withUnsafePointer(to: &address) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                bind(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard bindResult == 0, listen(fd, 1) == 0 else {
            close(fd)
            unlink(path)
            return false
        }
        // Owner-only: any local process can otherwise connect and permanently
        // become `connection`, blocking the real overlay.
        _ = chmod(path, 0o600)

        let source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: .main)
        source.setEventHandler { [weak self] in
            self?.acceptConnection()
        }
        source.setCancelHandler {
            close(fd)
        }
        source.resume()
        listenerFD = fd
        listenerSource = source
        return true
    }

    private func acceptConnection() {
        lock.lock()
        defer { lock.unlock() }
        guard listenerFD >= 0 else { return }
        let client = accept(listenerFD, nil, nil)
        guard client >= 0 else { return }
        enableNoSigPipe(client)

        var peerUid: uid_t = 0
        var peerGid: gid_t = 0
        if getpeereid(client, &peerUid, &peerGid) != 0 || peerUid != getuid() {
            close(client)
            return
        }

        listenerSource?.cancel()
        listenerSource = nil
        listenerFD = -1
        if let socketPath {
            unlink(socketPath)
            self.socketPath = nil
        }

        let handle = FileHandle(fileDescriptor: client, closeOnDealloc: true)
        connection = handle
        let queued = pending
        pending.removeAll()
        for message in queued {
            sendLocked(message)
        }
    }

    private func tearDownLocked() {
        // Cancel handler owns closing the listener FD — do not double-close.
        if let source = listenerSource {
            listenerSource = nil
            listenerFD = -1
            source.cancel()
        } else if listenerFD >= 0 {
            close(listenerFD)
            listenerFD = -1
        }
        if let socketPath {
            unlink(socketPath)
            self.socketPath = nil
        }
        try? connection?.close()
        connection = nil
        if let process, process.isRunning {
            process.terminate()
        }
        process = nil
        pending.removeAll()
    }
}

/// Finds or builds the overlay `.app` the pointer runs from.
///
/// Launch Services refuses a bundle whose signature does not cover it, and
/// Gatekeeper says so to the person at the screen: "MunimAgentCursor.app is
/// damaged and can't be opened" (#122). A copied binary keeps the signature it
/// was given as a lone file, which binds no Info.plist and seals no resources,
/// so every bundle used here is either shipped sealed or sealed by us.
enum OverlayBundle {
    /// Holds a fingerprint of the binary and Info.plist a bundle was built from.
    private static let stampName = "munim-overlay-source"

    static func ensureApp() -> URL? {
        let fm = FileManager.default
        let selfURL = sourceExecutable()

        // Shipped beside the binary (an embedding app's signed bundle, or one a
        // person put there): used exactly as shipped while its signature holds.
        // Copying our bytes into it would break that seal.
        let sibling = selfURL.deletingLastPathComponent().appendingPathComponent(overlayAppName, isDirectory: true)
        if hasBundleLayout(sibling) {
            if isSealed(sibling) { return sibling }
            fputs("munim-computer-use: agent cursor: \(sibling.path) is not validly signed; "
                + "using a sealed copy in the support directory\n", stderr)
        }

        // Otherwise build one in the support directory, where Launch Services
        // sees a stable path across rebuilds.
        let dir = Identity.current.supportDirectory
        let appURL = dir.appendingPathComponent(overlayAppName, isDirectory: true)
        do {
            try fm.createDirectory(at: dir, withIntermediateDirectories: true)
            try materialize(at: appURL, executable: selfURL)
            return appURL
        } catch {
            fputs("munim-computer-use: agent cursor: could not build \(appURL.path) (\(error.localizedDescription))\n", stderr)
            return hasBundleLayout(appURL) ? appURL : nil
        }
    }

    /// The installed binary. argv[0] names it even after `PrivateExecutable`
    /// re-executes from a private copy; a bare command name falls back to the
    /// running image.
    private static func sourceExecutable() -> URL {
        let named = URL(fileURLWithPath: CommandLine.arguments[0]).resolvingSymlinksInPath()
        if FileManager.default.isExecutableFile(atPath: named.path) { return named }
        return Bundle.main.executableURL?.resolvingSymlinksInPath() ?? named
    }

    private static func hasBundleLayout(_ appURL: URL) -> Bool {
        let fm = FileManager.default
        return fm.fileExists(atPath: executableURL(in: appURL).path)
            && fm.fileExists(atPath: contentsURL(of: appURL).appendingPathComponent("Info.plist").path)
    }

    private static func contentsURL(of appURL: URL) -> URL {
        appURL.appendingPathComponent("Contents", isDirectory: true)
    }

    private static func executableURL(in appURL: URL) -> URL {
        contentsURL(of: appURL)
            .appendingPathComponent("MacOS", isDirectory: true)
            .appendingPathComponent(overlayExecutableName)
    }

    private static func stampURL(in appURL: URL) -> URL {
        contentsURL(of: appURL)
            .appendingPathComponent("Resources", isDirectory: true)
            .appendingPathComponent(stampName)
    }

    /// What `codesign --verify --strict` checks: the executable's signature,
    /// a bound Info.plist and sealed resources, for every architecture.
    static func isSealed(_ appURL: URL) -> Bool {
        var code: SecStaticCode?
        guard SecStaticCodeCreateWithPath(appURL as CFURL, [], &code) == errSecSuccess, let code else {
            return false
        }
        let flags = SecCSFlags(rawValue: UInt32(kSecCSCheckAllArchitectures)
            | UInt32(kSecCSStrictValidate) | UInt32(kSecCSCheckNestedCode))
        return SecStaticCodeCheckValidity(code, flags, nil) == errSecSuccess
    }

    /// Keeps the bundle at `appURL` if it was built from this binary and is
    /// still sealed; otherwise builds a new one and swaps it in whole.
    private static func materialize(at appURL: URL, executable: URL) throws {
        let fm = FileManager.default
        let plist = overlayInfoPlist()
        let stamp = try fingerprint(executable: executable, plist: plist)
        if hasBundleLayout(appURL),
           (try? String(contentsOf: stampURL(in: appURL), encoding: .utf8)) == stamp,
           isSealed(appURL)
        {
            return
        }

        // Assembled and sealed beside the destination, then swapped in, so
        // another session launching the overlay never sees a half-built or
        // half-signed bundle.
        let staging = appURL.deletingLastPathComponent()
            .appendingPathComponent(".\(overlayExecutableName).\(getpid()).\(UUID().uuidString)", isDirectory: true)
        defer { try? fm.removeItem(at: staging) }
        let built = staging.appendingPathComponent(overlayAppName, isDirectory: true)
        let exe = executableURL(in: built)
        try fm.createDirectory(at: exe.deletingLastPathComponent(), withIntermediateDirectories: true)
        try fm.createDirectory(at: stampURL(in: built).deletingLastPathComponent(), withIntermediateDirectories: true)
        try plist.write(to: contentsURL(of: built).appendingPathComponent("Info.plist"), atomically: false, encoding: .utf8)
        try stamp.write(to: stampURL(in: built), atomically: false, encoding: .utf8)
        try fm.copyItem(at: executable, to: exe)
        try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: exe.path)
        // A downloaded binary's quarantine flag travels with the copy; on a
        // copy signed here it would turn the launch into a Gatekeeper prompt.
        _ = removexattr(exe.path, "com.apple.quarantine", 0)
        if !seal(built) {
            fputs("munim-computer-use: agent cursor: could not sign \(built.path); "
                + "macOS may call the overlay damaged\n", stderr)
        }
        try install(built, at: appURL)
    }

    /// Ad-hoc signs the bundle, which binds its Info.plist and seals its
    /// resources. The copy loses the Developer ID signature it had as a lone
    /// file; a locally made bundle needs only a valid one.
    private static func seal(_ appURL: URL) -> Bool {
        let codesign = Process()
        codesign.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
        codesign.arguments = ["--force", "--sign", "-", appURL.path]
        codesign.standardInput = FileHandle.nullDevice
        codesign.standardOutput = FileHandle.nullDevice
        let errors = Pipe()
        codesign.standardError = errors
        do {
            try codesign.run()
        } catch {
            fputs("munim-computer-use: agent cursor: codesign: \(error.localizedDescription)\n", stderr)
            return false
        }
        let output = errors.fileHandleForReading.readDataToEndOfFile()
        codesign.waitUntilExit()
        if codesign.terminationStatus != 0 {
            fputs("munim-computer-use: agent cursor: codesign: \(String(decoding: output, as: UTF8.self))", stderr)
            return false
        }
        return isSealed(appURL)
    }

    /// Moves `built` to `appURL`, swapping atomically with any bundle there
    /// (whose leftovers stay in `built`'s staging directory to be removed).
    private static func install(_ built: URL, at appURL: URL) throws {
        if rename(built.path, appURL.path) == 0 { return }
        // rename(2) will not replace a non-empty directory.
        guard errno == ENOTEMPTY || errno == EEXIST else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        if renamex_np(built.path, appURL.path, UInt32(RENAME_SWAP)) != 0 {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
    }

    private static func fingerprint(executable: URL, plist: String) throws -> String {
        var hasher = SHA256()
        hasher.update(data: try Data(contentsOf: executable, options: .mappedIfSafe))
        hasher.update(data: Data(plist.utf8))
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    private static var overlayDisplayName: String {
        let name = Identity.current.agentCursorName
        return name == Identity.defaultAgentCursorName ? "Munim Agent Cursor" : name
    }

    private static func overlayInfoPlist() -> String {
        """
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <plist version="1.0">
        <dict>
        	<key>CFBundleDevelopmentRegion</key>
        	<string>en</string>
        	<key>CFBundleExecutable</key>
        	<string>\(overlayExecutableName)</string>
        	<key>CFBundleIdentifier</key>
        	<string>\(overlayBundleIdentifier)</string>
        	<key>CFBundleInfoDictionaryVersion</key>
        	<string>6.0</string>
        	<key>CFBundleName</key>
        	<string>\(overlayDisplayName)</string>
        	<key>CFBundlePackageType</key>
        	<string>APPL</string>
        	<key>CFBundleShortVersionString</key>
        	<string>1.0</string>
        	<key>CFBundleVersion</key>
        	<string>1</string>
        	<key>LSMinimumSystemVersion</key>
        	<string>14.0</string>
        	<key>LSUIElement</key>
        	<true/>
        	<key>NSHighResolutionCapable</key>
        	<true/>
        	<key>NSPrincipalClass</key>
        	<string>NSApplication</string>
        </dict>
        </plist>
        """
    }
}

/// The overlay process itself.
enum AgentCursorOverlay {
    static func run(socketPath: String) -> Never {
        let application = NSApplication.shared
        // .accessory keeps it out of the Dock and stops it stealing focus.
        // LSUIElement in Info.plist does the same for Launch Services.
        application.setActivationPolicy(.accessory)
        let controller = OverlayController(socketPath: socketPath)
        application.delegate = controller
        // Build the window here rather than waiting for
        // applicationDidFinishLaunching: even inside a bundle the callback can
        // race the first move command, and an empty window list meant the
        // pointer never appeared for that click.
        controller.makeWindow()
        controller.listen()
        // NSApplication.delegate is weak; keep the controller alive for the run loop.
        withExtendedLifetime(controller) {
            application.run()
        }
        exit(0)
    }
}

private final class OverlayController: NSObject, NSApplicationDelegate {
    private let socketPath: String
    private var panel: NSPanel?
    private var view: BubbleView?
    private var socketHandle: FileHandle?
    private var socketBuffer = Data()
    private var animation: Timer?

    /// Generous panel so the glow, squash and travel lean have room.
    private let side: CGFloat = 112
    /// Distance from the panel's top-left corner to the cursor's hot point.
    fileprivate static let hotspot: CGFloat = 56

    /// Plane-style cubic flight in Quartz screen coordinates.
    /// Tip follows path tangent the whole way; path flares upright into the
    /// target so reorientation happens on approach — not after landing.
    private var current: CGPoint?
    private var target: CGPoint = .zero
    private var velocity: CGVector = .zero
    private var pathFrom: CGPoint = .zero
    private var pathC1: CGPoint = .zero
    private var pathC2: CGPoint = .zero
    private var pathTo: CGPoint = .zero
    private var pathElapsed: CFTimeInterval = 0
    private var pathDuration: CFTimeInterval = 0
    private var pathActive = false
    private var arcSign: CGFloat = 1
    private var lastTickAt: CFTimeInterval?
    /// Bumped on each fadeOut / begin so a stale fade completion cannot orderOut
    /// a pointer that already reappeared.
    private var fadeGeneration: UInt64 = 0

    init(socketPath: String) {
        self.socketPath = socketPath
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        makeWindow()
    }

    func makeWindow() {
        guard panel == nil else { return }
        let panel = NSPanel(
            contentRect: NSRect(x: 0, y: 0, width: side, height: side),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.ignoresMouseEvents = true
        // Above ordinary windows and full-screen apps, but still below system
        // alerts so it can never hide something the user must answer.
        panel.level = .screenSaver
        panel.collectionBehavior = [.canJoinAllSpaces, .stationary, .fullScreenAuxiliary, .ignoresCycle]
        let view = BubbleView(frame: NSRect(x: 0, y: 0, width: side, height: side))
        panel.contentView = view
        panel.alphaValue = 0
        self.panel = panel
        self.view = view
    }

    /// Connect to the server's socket and read move/hide commands without
    /// blocking the run loop.
    func listen() {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            NSApplication.shared.terminate(nil)
            return
        }

        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = socketPath.utf8CString
        guard pathBytes.count <= MemoryLayout.size(ofValue: address.sun_path) else {
            close(fd)
            NSApplication.shared.terminate(nil)
            return
        }
        withUnsafeMutablePointer(to: &address.sun_path) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: pathBytes.count) { dest in
                for (index, byte) in pathBytes.enumerated() {
                    dest[index] = byte
                }
            }
        }

        // The parent listens before openApplication returns; retry briefly in
        // case Launch Services schedules us first.
        var connected = false
        for _ in 0..<50 {
            let result = withUnsafePointer(to: &address) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                    connect(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
                }
            }
            if result == 0 {
                connected = true
                break
            }
            usleep(20_000)
        }
        guard connected else {
            close(fd)
            NSApplication.shared.terminate(nil)
            return
        }

        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        socketHandle = handle
        handle.readabilityHandler = { [weak self] handle in
            guard let self else { return }
            let data = handle.availableData
            if data.isEmpty {
                // The server exited; take the pointer with it.
                DispatchQueue.main.async { NSApplication.shared.terminate(nil) }
                return
            }
            self.socketBuffer.append(data)
            while let newline = self.socketBuffer.firstIndex(of: 0x0A) {
                let line = self.socketBuffer[self.socketBuffer.startIndex..<newline]
                self.socketBuffer = self.socketBuffer[self.socketBuffer.index(after: newline)...]
                guard !line.isEmpty,
                    let message = try? JSONSerialization.jsonObject(with: Data(line))
                        as? [String: Any]
                else { continue }
                DispatchQueue.main.async { self.handle(message) }
            }
        }
    }

    private func handle(_ message: [String: Any]) {
        if message["hide"] as? Bool == true {
            fadeOut()
            return
        }
        guard let x = message["x"] as? Int, let y = message["y"] as? Int else { return }
        // Servers before 0.18 sent no duration; fly at the old pace for them.
        requestedDuration = (message["ms"] as? Int).map { min(1, max(0, Double($0) / 1000)) }
        caption = (message["label"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        begin(CGPoint(x: x, y: y), popping: message["press"] as? Bool == true)
    }

    /// Flight time the server asked for (see PointerSpeed), or nil.
    private var requestedDuration: Double?
    /// Caption shown beside the pointer (point_at); nil hides it.
    private var caption: String? {
        didSet { if caption != oldValue { updateCaption() } }
    }
    private var captionPanel: NSPanel?
    private var captionField: NSTextField?

    private func updateCaption() {
        guard let text = caption else {
            captionPanel?.orderOut(nil)
            return
        }
        let panel: NSPanel
        let field: NSTextField
        if let existing = captionPanel, let existingField = captionField {
            panel = existing
            field = existingField
        } else {
            panel = NSPanel(
                contentRect: NSRect(x: 0, y: 0, width: 10, height: 10),
                styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
            panel.isOpaque = false
            panel.backgroundColor = .clear
            panel.hasShadow = true
            panel.ignoresMouseEvents = true
            panel.level = .screenSaver
            panel.collectionBehavior = [.canJoinAllSpaces, .stationary, .fullScreenAuxiliary, .ignoresCycle]
            let pill = NSView()
            pill.wantsLayer = true
            pill.layer?.backgroundColor = NSColor(calibratedRed: 0.13, green: 0.125, blue: 0.235, alpha: 0.92).cgColor
            pill.layer?.cornerRadius = 9
            pill.layer?.borderWidth = 1
            pill.layer?.borderColor = NSColor(calibratedRed: 0.76, green: 0.72, blue: 0.99, alpha: 0.55).cgColor
            field = NSTextField(labelWithString: "")
            field.font = NSFont.systemFont(ofSize: 13, weight: .medium)
            field.textColor = .white
            field.lineBreakMode = .byTruncatingTail
            pill.addSubview(field)
            panel.contentView = pill
            captionPanel = panel
            captionField = field
        }
        field.stringValue = text
        // A little slack: the label measures itself a hair narrower than it
        // draws, which truncated the last word.
        let size = field.intrinsicContentSize
        let width = min(420, ceil(size.width) + 6) + 18
        let height = ceil(size.height) + 10
        panel.setContentSize(NSSize(width: width, height: height))
        field.frame = NSRect(x: 9, y: 5, width: width - 18, height: ceil(size.height))
        if let current { placeCaption(current) }
        panel.alphaValue = 1
        panel.orderFrontRegardless()
    }

    /// Below and to the right of the pointer's tip, clear of the arrow.
    private func placeCaption(_ point: CGPoint) {
        guard let captionPanel, caption != nil else { return }
        let primary =
            NSScreen.screens.first(where: { $0.frame.origin == .zero })
            ?? NSScreen.main
            ?? NSScreen.screens.first
        guard let primary else { return }
        let flippedY = primary.frame.maxY - point.y
        captionPanel.setFrameTopLeftPoint(NSPoint(x: point.x + 18, y: flippedY - 30))
    }

    private func begin(_ point: CGPoint, popping _: Bool) {
        let panel = ensurePanel()
        target = point

        let fresh = current == nil || !panel.isVisible || panel.alphaValue < 0.05
        if fresh {
            fadeGeneration &+= 1
            current = point
            velocity = .zero
            pathActive = false
            view?.tilt = 0
            place(point)
            // Fade in — never pop to full opacity.
            panel.alphaValue = 0
            panel.orderFrontRegardless()
            NSAnimationContext.runAnimationGroup({ ctx in
                ctx.duration = 0.50
                ctx.timingFunction = CAMediaTimingFunction(name: .easeOut)
                panel.animator().alphaValue = 1
            })
            startAnimating()
            return
        }

        // Cancel any in-flight fade-out / keep fully visible while moving.
        fadeGeneration &+= 1
        panel.alphaValue = 1
        let from = current ?? point
        let dx = point.x - from.x
        let dy = point.y - from.y
        let dist = hypot(dx, dy)
        if dist < 3 {
            current = point
            velocity = .zero
            pathActive = false
            view?.tilt = 0
            place(point)
            startAnimating()
            return
        }

        // Gentle cubic: leave along current facing (or chord), slight bank,
        // flare upright into the click. Handles stay modest so it never
        // teleports around the screen.
        arcSign *= -1
        let handle = min(72, max(22, dist * 0.18))
        let nx = -dy / dist
        let ny = dx / dist

        let startDir: CGVector
        if let view, abs(view.tilt) > 0.08 {
            let ang = -view.tilt
            startDir = CGVector(dx: sin(ang), dy: -cos(ang))
        } else {
            startDir = CGVector(dx: dx / dist, dy: dy / dist)
        }

        pathFrom = from
        pathTo = point
        let depart = min(handle, dist * 0.28)
        pathC1 = CGPoint(
            x: from.x + startDir.dx * depart + nx * min(36, dist * 0.10) * arcSign,
            y: from.y + startDir.dy * depart + ny * min(36, dist * 0.10) * arcSign
        )
        // Approach from "below" (Quartz Y-down) so final tangent is screen-up
        // → tip already upright as it arrives.
        let approach = min(handle * 0.85, max(20, dist * 0.16))
        pathC2 = CGPoint(x: point.x, y: point.y + approach)

        pathDuration = requestedDuration ?? min(0.45, max(0.12, 0.10 + Double(dist) / 1800.0))
        pathElapsed = 0
        pathActive = true
        velocity = .zero
        lastTickAt = nil
        startAnimating()
    }

    private func ensurePanel() -> NSPanel {
        if let panel { return panel }
        makeWindow()
        return panel!
    }

    private func startAnimating() {
        guard animation == nil else { return }
        let timer = Timer(timeInterval: 1.0 / 60.0, repeats: true) { [weak self] _ in self?.tick() }
        RunLoop.main.add(timer, forMode: .common)
        animation = timer
    }

    private func tick() {
        guard let view else { return }
        var busy = false

        let now = CACurrentMediaTime()
        let dt = min(1.0 / 30.0, max(1.0 / 120.0, lastTickAt.map { now - $0 } ?? (1.0 / 60.0)))
        lastTickAt = now

        if pathActive, var cur = current {
            pathElapsed += dt
            let u = min(1.0, pathElapsed / max(0.001, pathDuration))
            // Ease-in-out along the flight path.
            let t = u * u * (3 - 2 * u)
            let pos = Self.cubicBezier(pathFrom, pathC1, pathC2, pathTo, CGFloat(t))
            let tan = Self.cubicBezierTangent(pathFrom, pathC1, pathC2, pathTo, CGFloat(t))
            velocity = CGVector(
                dx: (pos.x - cur.x) / CGFloat(dt),
                dy: (pos.y - cur.y) / CGFloat(dt)
            )
            cur = pos
            current = cur
            view.velocity = velocity

            // Tip tracks path tangent continuously — the turn into upright is
            // the last part of the curve, not a settle spin after arrival.
            let tanLen = hypot(tan.dx, tan.dy)
            if tanLen > 0.001 {
                let desired = -atan2(tan.dx, -tan.dy)
                var delta = desired - view.tilt
                while delta > .pi { delta -= 2 * .pi }
                while delta < -.pi { delta += 2 * .pi }
                // Slight lag early; tighten on final flare so tip matches path.
                let follow = min(1, 0.16 + CGFloat(t) * 0.55 + CGFloat(dt) * 7)
                view.tilt += delta * follow
            }

            if u >= 1 {
                current = pathTo
                velocity = .zero
                view.velocity = .zero
                view.tilt = 0
                pathActive = false
            }
            busy = true
            place(current ?? pathTo)
        }

        if panel?.isVisible == true, (panel?.alphaValue ?? 0) > 0.05 {
            view.phase += 0.08
            busy = true
        }
        view.needsDisplay = true

        if !busy {
            animation?.invalidate()
            animation = nil
            lastTickAt = nil
        }
    }

    private static func cubicBezier(
        _ p0: CGPoint, _ p1: CGPoint, _ p2: CGPoint, _ p3: CGPoint, _ t: CGFloat
    ) -> CGPoint {
        let o = 1 - t
        let o2 = o * o
        let t2 = t * t
        return CGPoint(
            x: o2 * o * p0.x + 3 * o2 * t * p1.x + 3 * o * t2 * p2.x + t2 * t * p3.x,
            y: o2 * o * p0.y + 3 * o2 * t * p1.y + 3 * o * t2 * p2.y + t2 * t * p3.y
        )
    }

    private static func cubicBezierTangent(
        _ p0: CGPoint, _ p1: CGPoint, _ p2: CGPoint, _ p3: CGPoint, _ t: CGFloat
    ) -> CGVector {
        let o = 1 - t
        return CGVector(
            dx: 3 * o * o * (p1.x - p0.x) + 6 * o * t * (p2.x - p1.x) + 3 * t * t * (p3.x - p2.x),
            dy: 3 * o * o * (p1.y - p0.y) + 6 * o * t * (p2.y - p1.y) + 3 * t * t * (p3.y - p2.y)
        )
    }

    private func place(_ point: CGPoint) {
        guard let panel else { return }
        let primary =
            NSScreen.screens.first(where: { $0.frame.origin == .zero })
            ?? NSScreen.main
            ?? NSScreen.screens.first
        guard let primary else { return }
        let flippedY = primary.frame.maxY - point.y
        panel.setFrameOrigin(NSPoint(
            x: point.x - OverlayController.hotspot,
            y: flippedY - side + OverlayController.hotspot
        ))
        panel.orderFrontRegardless()
        placeCaption(point)
    }

    private func fadeOut() {
        caption = nil
        guard let panel, panel.isVisible else { return }
        pathActive = false
        fadeGeneration &+= 1
        let generation = fadeGeneration
        NSAnimationContext.runAnimationGroup({ ctx in
            ctx.duration = 0.35
            panel.animator().alphaValue = 0
        }, completionHandler: { [weak self] in
            guard let self else { return }
            // Ignore completions from a fade that was superseded by a new move.
            guard generation == self.fadeGeneration else { return }
            if panel.alphaValue < 0.05 {
                panel.orderOut(nil)
                self.animation?.invalidate()
                self.animation = nil
            }
        })
    }
}

/// Soft translucent bubble: lavender glow, rounded arrow, path heading,
/// idle breathe. No click ring.
private final class BubbleView: NSView {
    var phase: CGFloat = 0
    /// Unused for drawing now (no squash); kept so motion code can still assign it.
    var velocity: CGVector = .zero
    /// Path heading in radians (2D spin only); upright (0) when landed.
    var tilt: CGFloat = 0

    override func draw(_ dirtyRect: NSRect) {
        guard let ctx = NSGraphicsContext.current?.cgContext else { return }
        let tip = CGPoint(x: OverlayController.hotspot, y: bounds.maxY - OverlayController.hotspot)

        let lavender = NSColor(calibratedRed: 0.76, green: 0.72, blue: 0.99, alpha: 1)
        let purple = NSColor(calibratedRed: 0.58, green: 0.52, blue: 0.94, alpha: 1)
        let breathe = 1 + 0.03 * sin(phase)

        if let wash = CGGradient(
            colorsSpace: CGColorSpaceCreateDeviceRGB(),
            colors: [
                lavender.withAlphaComponent(0.72).cgColor,
                lavender.withAlphaComponent(0.38).cgColor,
                purple.withAlphaComponent(0.14).cgColor,
                purple.withAlphaComponent(0).cgColor,
            ] as CFArray,
            locations: [0, 0.30, 0.65, 1]
        ) {
            let glowR: CGFloat = 34 * breathe
            let center = CGPoint(x: tip.x + 6, y: tip.y - 9)
            ctx.drawRadialGradient(
                wash,
                startCenter: center, startRadius: 0,
                endCenter: center, endRadius: glowR,
                options: []
            )
        }

        ctx.saveGState()
        ctx.translateBy(x: tip.x, y: tip.y)
        // Pure 2D: rotate in the plane only — never squash/stretch (reads as 3D).
        ctx.rotate(by: tilt)

        let corners = [
            NSPoint(x: 0, y: 0),
            NSPoint(x: 24, y: -11),
            NSPoint(x: 14.5, y: -16.5),
            NSPoint(x: 7, y: -28),
        ]
        let radius: CGFloat = 2.6
        let arrow = NSBezierPath()
        func midpoint(_ a: NSPoint, _ b: NSPoint) -> NSPoint {
            NSPoint(x: (a.x + b.x) / 2, y: (a.y + b.y) / 2)
        }
        arrow.move(to: midpoint(corners[corners.count - 1], corners[0]))
        for i in 0..<corners.count {
            arrow.appendArc(
                from: corners[i],
                to: corners[(i + 1) % corners.count],
                radius: radius
            )
        }
        arrow.close()
        arrow.lineJoinStyle = .round
        arrow.lineCapStyle = .round

        ctx.saveGState()
        arrow.addClip()
        let deep = NSColor(calibratedRed: 0.22, green: 0.20, blue: 0.38, alpha: 0.96)
        let body = NSColor(calibratedRed: 0.34, green: 0.32, blue: 0.52, alpha: 0.96)
        if let fill = NSGradient(starting: deep, ending: body) {
            fill.draw(in: arrow.bounds, angle: 40)
        }
        ctx.restoreGState()

        ctx.saveGState()
        ctx.setShadow(
            offset: .zero,
            blur: 6,
            color: lavender.withAlphaComponent(0.55).cgColor
        )
        arrow.lineWidth = 2.8
        NSColor(calibratedWhite: 1.0, alpha: 1).setStroke()
        arrow.stroke()
        ctx.restoreGState()

        arrow.lineWidth = 2.6
        NSColor(calibratedWhite: 0.99, alpha: 1).setStroke()
        arrow.stroke()

        ctx.restoreGState()
    }
}

/// How fast the agent pointer flies, and how long an action waits for it to
/// land. `COMPUTER_USE_SPEED` = `smooth` (the pre-0.18 pace), `fast` (the
/// default) or `fastest` (actions never wait; the pointer catches up). Same
/// numbers as the Rust server's `PointerSpeed`.
enum PointerSpeed: String {
    case smooth, fast, fastest

    static let current = parse(Identity.current.tunable("SPEED"))

    static func parse(_ raw: String?) -> PointerSpeed {
        let value = raw?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
        return PointerSpeed(rawValue: value) ?? .fast
    }

    /// The overlay's flight time over `distance` points (nil: first show).
    func flightSeconds(distance: Double?) -> Double {
        let d = distance ?? 0
        switch self {
        case .smooth: return min(0.45, max(0.12, 0.10 + d / 1800))
        case .fast, .fastest: return min(0.18, max(0.06, 0.05 + d / 4000))
        }
    }

    /// How long an action waits after sending the move.
    func waitSeconds(distance: Double?) -> Double {
        switch self {
        case .fastest:
            return 0
        case .smooth:
            guard let d = distance else { return 0.10 }
            return d < 2 ? 0.06 : flightSeconds(distance: d) + 0.04
        case .fast:
            guard let d = distance else { return 0.03 }
            return d < 2 ? 0 : flightSeconds(distance: d) + 0.02
        }
    }
}
