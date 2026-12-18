import Foundation

// start_recording / stop_recording: write what the agent does to a folder.
//
// Every top-level tools/call while recording becomes a step: the tool, its
// arguments, how long it took, whether it failed, the start of its result, and
// after a successful action a screenshot of the app or tab it acted on. The
// screenshot is taken after the tool's result is ready and never added to it.
// stop_recording writes steps.json and replay.json (the actions as a run_steps
// list). Same layout and wording as the Rust server.

final class Recorder: @unchecked Sendable {
    static let shared = Recorder()

    private let lock = NSLock()
    private var directory: URL?
    private var screenshots = true
    private var started = Date()
    private var steps: [[String: Any]] = []
    private var shots = 0

    private static let resultChars = 4000
    private static let shotWidth = 1280

    var isRecording: Bool {
        lock.lock()
        defer { lock.unlock() }
        return directory != nil
    }

    func start(_ args: [String: Any]) -> [String: Any] {
        lock.lock()
        defer { lock.unlock() }
        if let directory {
            return textResult("error: already recording to \(directory.path); stop_recording first", isError: true)
        }
        let dir: URL
        if let raw = args["dir"] as? String, !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            dir = URL(fileURLWithPath: (raw as NSString).expandingTildeInPath, isDirectory: true)
        } else {
            let stamp = DateFormatter()
            stamp.dateFormat = "yyyyMMdd-HHmmss"
            stamp.locale = Locale(identifier: "en_US_POSIX")
            dir = Identity.current.supportDirectory
                .appendingPathComponent("recordings", isDirectory: true)
                .appendingPathComponent(stamp.string(from: Date()), isDirectory: true)
        }
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        } catch {
            return textResult("error: could not create \(dir.path): \(error.localizedDescription)", isError: true)
        }
        directory = dir
        screenshots = (args["screenshots"] as? Bool) ?? true
        started = Date()
        steps = []
        shots = 0
        return textResult("recording to \(dir.path)\(screenshots ? ", with a screenshot after each action" : ""); call stop_recording to finish")
    }

    func stop() -> [String: Any] {
        lock.lock()
        guard let dir = directory else {
            lock.unlock()
            return textResult("error: not recording", isError: true)
        }
        let recorded = steps
        let pictures = shots
        let began = started
        directory = nil
        steps = []
        lock.unlock()
        let (actions, written) = Self.write(dir: dir, steps: recorded, started: began)
        var line = "stopped recording: \(recorded.count) step\(recorded.count == 1 ? "" : "s") (\(actions) action\(actions == 1 ? "" : "s")) in \(dir.path) — steps.json, replay.json, \(pictures) screenshot\(pictures == 1 ? "" : "s")"
        if actions > maxSteps { line += ". replay.json holds more than the \(maxSteps) steps one run_steps call takes: run it in parts" }
        if let written { return textResult("error: \(written)", isError: true) }
        return textResult(line)
    }

    /// Best effort when the server exits mid-recording.
    func flushOnExit() {
        lock.lock()
        guard let dir = directory else { lock.unlock(); return }
        let recorded = steps
        let began = started
        directory = nil
        lock.unlock()
        _ = Self.write(dir: dir, steps: recorded, started: began)
    }

    /// Record one top-level call. Cheap when not recording.
    func record(_ name: String, _ args: [String: Any], _ result: [String: Any], ms: Int) {
        lock.lock()
        guard let dir = directory else { lock.unlock(); return }
        let number = steps.count + 1
        let wantShot = screenshots
        lock.unlock()

        let isError = (result["isError"] as? Bool) == true
        let items = result["content"] as? [[String: Any]] ?? []
        var text = items.first(where: { ($0["type"] as? String) == "text" })?["text"] as? String ?? ""
        if text.count > Self.resultChars { text = String(text.prefix(Self.resultChars)) + "…" }
        var step: [String: Any] = [
            "n": number, "tool": name, "args": Self.scrub(args), "ms": ms, "isError": isError, "result": text,
        ]
        if wantShot, !isError, !isReadOnlyTool(name) {
            switch Self.screenshot(after: name, args) {
            case .some(.success(let data)):
                let file = String(format: "%03d-%@.png", number, name)
                do {
                    try data.write(to: dir.appendingPathComponent(file))
                    step["screenshot"] = file
                    lock.lock(); shots += 1; lock.unlock()
                } catch {
                    step["screenshotError"] = error.localizedDescription
                }
            case .some(.failure(let why)):
                step["screenshotError"] = why
            case .none:
                break
            }
        }
        lock.lock()
        if directory == dir { steps.append(step) }
        lock.unlock()
    }

    /// Arguments without anything secret. Credential prompts carry no values,
    /// and password fields refuse typing, but a key named password is dropped
    /// wherever it appears.
    private static func scrub(_ value: Any) -> Any {
        if let map = value as? [String: Any] {
            var out: [String: Any] = [:]
            for (key, item) in map where !["password", "secret", "token"].contains(key.lowercased()) {
                out[key] = scrub(item)
            }
            return out
        }
        if let list = value as? [Any] { return list.map(scrub) }
        return value
    }

    private enum Shot { case success(Data), failure(String) }

    /// The app or tab the action worked on, as a PNG; nil when there is no
    /// obvious target.
    private static func screenshot(after name: String, _ args: [String: Any]) -> Shot? {
        if name.hasPrefix("browser_") {
            guard let tab = args["tab_id"] as? Int else { return nil }
            var shotArgs: [String: Any] = ["tab_id": tab, "max_width": shotWidth]
            if let session = args["session_id"] { shotArgs["session_id"] = session }
            let result = browserScreenshotResult(shotArgs)
            let items = result["content"] as? [[String: Any]] ?? []
            if let image = items.first(where: { ($0["type"] as? String) == "image" }),
               let base64 = image["data"] as? String, let data = Data(base64Encoded: base64) {
                return .success(data)
            }
            return .failure(items.first?["text"] as? String ?? "no image")
        }
        let query = (args["app"] as? String) ?? (lastAppStateArgs?["app"] as? String)
        guard let query, let resolved = resolveApp(query) else { return nil }
        if PolicyStore.checkApp(resolved.app) != nil { return nil }
        guard let shot = captureWindow(pid: resolved.app.processIdentifier, maxWidth: shotWidth, encoding: .png) else {
            return .failure("could not capture \(resolved.app.localizedName ?? query)")
        }
        return .success(shot.data)
    }

    /// Writes steps.json and replay.json; returns the action count and an error, if any.
    private static func write(dir: URL, steps: [[String: Any]], started: Date) -> (Int, String?) {
        let iso = ISO8601DateFormatter()
        let replay = steps.filter { step in
            guard let tool = step["tool"] as? String, (step["isError"] as? Bool) != true else { return false }
            return !isReadOnlyTool(tool) && tool != "browser_request_credentials" && tool != "run_steps"
                && !scriptForbiddenTools.contains(tool)
        }.map { step -> [String: Any] in
            var args = step["args"] as? [String: Any] ?? [:]
            args["return_state"] = nil
            args["state_query"] = nil
            return ["tool": step["tool"] ?? "", "args": args]
        }
        let summary: [String: Any] = [
            "version": serverVersion, "started": iso.string(from: started), "stopped": iso.string(from: Date()), "steps": steps,
        ]
        do {
            let options: JSONSerialization.WritingOptions = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
            try JSONSerialization.data(withJSONObject: summary, options: options).write(to: dir.appendingPathComponent("steps.json"))
            try JSONSerialization.data(withJSONObject: ["steps": replay], options: options).write(to: dir.appendingPathComponent("replay.json"))
        } catch {
            return (replay.count, "could not write the recording to \(dir.path): \(error.localizedDescription)")
        }
        return (replay.count, nil)
    }
}
