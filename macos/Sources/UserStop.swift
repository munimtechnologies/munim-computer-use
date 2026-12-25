import CoreGraphics
import Foundation

// Escape twice: the person at the computer takes over.
//
// The agent works in the background, so the person can keep using the Mac,
// but they also need a way to say "stop" that does not depend on finding the
// agent's chat window. Pressing Escape twice in quick succession while an
// agent is active refuses every action (anything not read-only) until the
// agent goes quiet, with an error that tells it to stop and ask.
//
// The physical key is read by polling the HID state, not with an event tap:
// polling needs no extra permission, cannot slow down or swallow the person's
// typing, and only ever sees real hardware keys, so an Escape the agent sends
// to an app (which goes to that app's process) does not count.
//
// `COMPUTER_USE_ESCAPE_STOP=0` turns it off. Same rules as the Rust server's
// `escape_stop` module.

/// The pure state machine, timed by the caller so it can be tested.
struct EscapeStopState {
    /// An Escape counts only while a tool call started this recently.
    static let armWindow: TimeInterval = 20
    /// Two presses this close together stop the agent.
    static let pairWindow: TimeInterval = 0.7
    /// A press this soon after the agent sent Escape itself is the agent's.
    static let agentEscapeWindow: TimeInterval = 0.4

    /// Stopped ends once no tool call has come for this long.
    var clearAfter: TimeInterval = 15
    private(set) var stopped = false
    private var lastCall = -TimeInterval.infinity
    private var lastPress = -TimeInterval.infinity
    private var lastAgentEscape = -TimeInterval.infinity

    /// A tool call is starting. Returns whether it must be refused (if the
    /// tool acts).
    mutating func toolCall(at now: TimeInterval) -> Bool {
        if stopped, now - lastCall >= clearAfter {
            stopped = false
            lastPress = -.infinity
        }
        lastCall = now
        return stopped
    }

    /// No tool call has started for `time`.
    func quiet(for time: TimeInterval, at now: TimeInterval) -> Bool {
        now - lastCall >= time
    }

    mutating func agentSentEscape(at now: TimeInterval) {
        lastAgentEscape = now
    }

    /// A physical Escape went down. Returns true when this press stopped the agent.
    mutating func escapePressed(at now: TimeInterval) -> Bool {
        guard !stopped else { return false }
        if now - lastAgentEscape < Self.agentEscapeWindow { return false }
        guard now - lastCall <= Self.armWindow else {
            lastPress = -.infinity
            return false
        }
        if now - lastPress <= Self.pairWindow {
            stopped = true
            lastPress = -.infinity
            return true
        }
        lastPress = now
        return false
    }
}

final class UserStop: @unchecked Sendable {
    static let shared = UserStop()

    /// What a refused tool says: who stopped it, and what to do now.
    static var refusal: String {
        shared.lock.lock()
        defer { shared.lock.unlock() }
        if shared.state.stopped || !shared.byVoice {
            return "error: stopped_by_user: the person at the computer pressed Escape twice to take over. "
                + "Stop now, do not retry this or any other action, and ask them what to do next."
        }
        return "error: stopped_by_user: the person at the computer said \"stop\". "
            + "Stop now, do not retry this or any other action, and call listen to hear what they want next."
    }

    private let lock = NSLock()
    private var state = EscapeStopState()
    /// The person said "stop" to voice control. Quiet does not lift this,
    /// listening does.
    private var byVoice = false
    private var started = false
    private let enabled = !envFlagDisabled("ESCAPE_STOP")
    /// Test hook: SIGUSR1 counts as an Escape press and stops clear after 2 s.
    private let testSignal = ProcessInfo.processInfo.environment["COMPUTER_USE_TEST_ESCAPE_SIGNAL"] == "1"
    private var signalSource: DispatchSourceSignal?

    private static func now() -> TimeInterval { ProcessInfo.processInfo.systemUptime }

    /// Start watching the key, once. Cheap: one 25 ms poll of the HID state.
    func start() {
        lock.lock()
        defer { lock.unlock() }
        guard enabled, !started else { return }
        started = true
        if testSignal {
            state.clearAfter = 2
            signal(SIGUSR1, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: SIGUSR1, queue: .global())
            source.setEventHandler { [weak self] in self?.pressed() }
            source.resume()
            signalSource = source
        }
        spawnBlockingThread("escape-stop") { [weak self] in
            var wasDown = false
            while let self {
                // 0x35 = kVK_Escape. hidSystemState: hardware keys only.
                let down = CGEventSource.keyState(.hidSystemState, key: 0x35)
                if down && !wasDown { self.pressed() }
                wasDown = down
                usleep(25_000)
            }
        }
    }

    private func pressed() {
        lock.lock()
        let stopped = state.escapePressed(at: Self.now())
        lock.unlock()
        guard stopped else { return }
        fputs("munim-computer-use: the user pressed Escape twice; actions are refused until the agent goes quiet\n", stderr)
        AgentCursor.shared.hide()
        Speaker.shared.stop()
    }

    /// Called as each tools/call starts. Returns the refusal for a tool that
    /// acts while stopped, or nil.
    func admit(_ tool: String) -> String? {
        lock.lock()
        let stopped = state.toolCall(at: Self.now()) || byVoice
        lock.unlock()
        return stopped && !Self.runsWhileStopped(tool) ? Self.refusal : nil
    }

    /// Tools that look, and the one that closes the microphone.
    static func runsWhileStopped(_ tool: String) -> Bool {
        tool == "voice_control" || isReadOnlyTool(tool)
    }

    /// The person said "stop" (true), or the agent is listening again (false).
    func voiceStop(_ stop: Bool) {
        lock.lock()
        byVoice = stop
        lock.unlock()
    }

    /// Whether no tool call has started for `time`.
    func quiet(for time: TimeInterval) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return state.quiet(for: time, at: Self.now())
    }

    /// For steps inside one call (run_steps) and long waits: stopped right now?
    var isStopped: Bool {
        lock.lock()
        defer { lock.unlock() }
        return state.stopped || byVoice
    }

    func noteAgentEscape() {
        lock.lock()
        state.agentSentEscape(at: Self.now())
        lock.unlock()
    }
}

/// Read-only tools stay available while stopped, so the agent can still look.
func isReadOnlyTool(_ name: String) -> Bool {
    let def = advertisedToolDefs().first { ($0["name"] as? String) == name }
    return ((def?["annotations"] as? [String: Any])?["readOnlyHint"] as? Bool) == true
}
