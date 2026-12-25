import AVFoundation
import Foundation
import Speech

// speak and listen: talk with the person at the computer.
//
// speak uses the system text-to-speech voice. listen records from the
// microphone and transcribes on this Mac (SFSpeechRecognizer, on-device when
// the language supports it). The microphone and speech-recognition
// permissions belong to the app that started the server (see
// ListenPermissions). Escape pressed twice stops both.

final class Speaker: NSObject, AVSpeechSynthesizerDelegate, @unchecked Sendable {
    static let shared = Speaker()

    private let synthesizer = AVSpeechSynthesizer()
    private let lock = NSLock()
    private var finished: DispatchSemaphore?
    /// The speech `finished` belongs to; one it cut short ends too.
    private var current: AVSpeechUtterance?

    override init() {
        super.init()
        synthesizer.delegate = self
    }

    func speak(_ args: [String: Any]) -> String {
        guard let text = args["text"] as? String, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return "error: missing required argument 'text'"
        }
        if text.count > 1000 { return "error: text is longer than 1000 characters" }
        var rate = 1.0
        if let raw = args["rate"], !(raw is NSNull) {
            guard let value = (raw as? NSNumber)?.doubleValue, value >= 0.5, value <= 2 else {
                return "error: rate must be a number from 0.5 to 2"
            }
            rate = value
        }
        let wait = (args["wait"] as? Bool) ?? true
        let utterance = AVSpeechUtterance(string: text)
        if let wanted = (args["voice"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), !wanted.isEmpty {
            guard let voice = Self.voice(named: wanted) else {
                let some = AVSpeechSynthesisVoice.speechVoices().prefix(8).map { "\($0.name) (\($0.language))" }.joined(separator: ", ")
                return "error: no voice matches \"\(wanted)\"; some there are: \(some)"
            }
            utterance.voice = voice
        }
        utterance.rate = Float(min(max(Double(AVSpeechUtteranceDefaultSpeechRate) * rate,
                                       Double(AVSpeechUtteranceMinimumSpeechRate)),
                                   Double(AVSpeechUtteranceMaximumSpeechRate)))
        let done = DispatchSemaphore(value: 0)
        lock.lock()
        finished = done
        current = utterance
        lock.unlock()
        // Voice control must not take the agent's voice for the person's.
        VoiceControl.shared.mute(true)
        DispatchQueue.main.async {
            if self.synthesizer.isSpeaking { self.synthesizer.stopSpeaking(at: .immediate) }
            self.synthesizer.speak(utterance)
        }
        let quoted = text.count > 60 ? String(text.prefix(60)) + "…" : text
        guard wait else { return "said \"\(quoted)\" (still speaking)" }
        // Long enough for 1000 characters at the slowest rate.
        if done.wait(timeout: .now() + 180) == .timedOut { return "error: speech did not finish within 180 s" }
        if UserStop.shared.isStopped { return UserStop.refusal }
        return "said \"\(quoted)\""
    }

    func stop() {
        DispatchQueue.main.async {
            if self.synthesizer.isSpeaking { self.synthesizer.stopSpeaking(at: .immediate) }
        }
    }

    private static func voice(named wanted: String) -> AVSpeechSynthesisVoice? {
        let voices = AVSpeechSynthesisVoice.speechVoices()
        let lower = wanted.lowercased()
        if let exact = voices.first(where: { $0.name.lowercased() == lower || $0.identifier.lowercased() == lower }) { return exact }
        // A language code such as en-US, en_US or en.
        let language = lower.replacingOccurrences(of: "_", with: "-")
        if language.range(of: "^[a-z]{2,3}(-[a-z0-9]{2,4})?$", options: .regularExpression) != nil {
            if let voice = AVSpeechSynthesisVoice(language: language) { return voice }
            if let voice = voices.first(where: { $0.language.lowercased().hasPrefix(language) }) { return voice }
        }
        return voices.first(where: { $0.name.lowercased().contains(lower) })
    }

    private func signalFinished(_ utterance: AVSpeechUtterance) {
        lock.lock()
        guard current === utterance else {
            lock.unlock()
            return
        }
        let done = finished
        finished = nil
        current = nil
        lock.unlock()
        VoiceControl.shared.mute(false)
        done?.signal()
    }

    func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) { signalFinished(utterance) }
    func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didCancel utterance: AVSpeechUtterance) { signalFinished(utterance) }
}

func toolSpeak(_ args: [String: Any]) -> String { Speaker.shared.speak(args) }

/// Microphone and speech-recognition permission for listen.
///
/// macOS gives a command-line tool the permissions of the app that started it,
/// so there is nothing to ask once that app has them. The first request is the
/// risky moment: if that app's Info.plist lacks a usage description, TCC ends
/// the process that asked. So the request runs in a child (this binary with
/// `authorize-listen`), and a child that dies takes only itself down. The
/// server's own executable carries no Info.plist on purpose: one would be bound
/// into its signature and break the agent-cursor overlay bundle, which is a
/// copy of this executable with its own Info.plist.
enum ListenPermissions {
    static func ensure(microphone: Bool = true) -> String? {
        let needsSpeech = SFSpeechRecognizer.authorizationStatus() == .notDetermined
        let needsMic = microphone && AVCaptureDevice.authorizationStatus(for: .audio) == .notDetermined
        if needsSpeech || needsMic, let problem = askInChild() { return problem }
        switch SFSpeechRecognizer.authorizationStatus() {
        case .authorized: break
        case .notDetermined:
            return "error: speech recognition permission was not answered. macOS asks the app that runs this server; allow it in System Settings → Privacy & Security → Speech Recognition, then try again"
        default:
            return "error: speech recognition is not allowed for the app that runs this server. Allow it in System Settings → Privacy & Security → Speech Recognition, then try again"
        }
        guard !microphone || AVCaptureDevice.authorizationStatus(for: .audio) == .authorized else {
            return "error: the microphone is not allowed for the app that runs this server. Allow it in System Settings → Privacy & Security → Microphone, then try again"
        }
        return nil
    }

    private static func askInChild() -> String? {
        guard let path = Bundle.main.executablePath ?? CommandLine.arguments.first else { return nil }
        let child = Process()
        child.executableURL = URL(fileURLWithPath: path)
        child.arguments = ["authorize-listen"]
        child.standardOutput = FileHandle.nullDevice
        child.standardError = FileHandle.nullDevice
        do { try child.run() } catch { return nil }
        let deadline = Date().addingTimeInterval(75)
        while child.isRunning && Date() < deadline { usleep(100_000) }
        if child.isRunning {
            child.terminate()
            return "error: the permission request for listen was not answered within 75 s; allow Speech Recognition and Microphone for the app that runs this server in System Settings → Privacy & Security, then try again"
        }
        if child.terminationReason == .uncaughtSignal {
            return "error: macOS would not ask for speech-recognition or microphone permission on behalf of the app that runs this server (that app declares no use of them). Allow it in System Settings → Privacy & Security → Speech Recognition and Microphone, or run the agent from an app that can ask"
        }
        return nil
    }

    /// The child: ask, wait for the answers, exit.
    static func authorizeAndExit() -> Never {
        let asked = DispatchSemaphore(value: 0)
        if SFSpeechRecognizer.authorizationStatus() == .notDetermined {
            SFSpeechRecognizer.requestAuthorization { _ in asked.signal() }
            _ = asked.wait(timeout: .now() + 70)
        }
        if AVCaptureDevice.authorizationStatus(for: .audio) == .notDetermined {
            AVCaptureDevice.requestAccess(for: .audio) { _ in asked.signal() }
            _ = asked.wait(timeout: .now() + 70)
        }
        exit(0)
    }
}

/// listen: microphone → text, on this Mac.
func toolListen(_ args: [String: Any]) -> String {
    var timeout = 10.0
    if let raw = args["timeout_seconds"], !(raw is NSNull) {
        guard let value = (raw as? NSNumber)?.doubleValue, value >= 1, value <= 60 else {
            return "error: timeout_seconds must be a number from 1 to 60"
        }
        timeout = value
    }
    if let heard = VoiceControl.shared.listen(timeout) { return heard }
    let locale: Locale
    if let code = (args["language"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), !code.isEmpty {
        locale = Locale(identifier: code.replacingOccurrences(of: "_", with: "-"))
    } else {
        locale = Locale.current
    }
    guard let recognizer = SFSpeechRecognizer(locale: locale) else {
        return "error: there is no speech recognizer for \(locale.identifier) on this Mac"
    }

    // Permissions belong to the app that started this server.
    if let problem = ListenPermissions.ensure() { return problem }
    guard recognizer.isAvailable else { return "error: speech recognition is not available right now" }

    let request = SFSpeechAudioBufferRecognitionRequest()
    request.shouldReportPartialResults = true
    if recognizer.supportsOnDeviceRecognition { request.requiresOnDeviceRecognition = true }
    let engine = AVAudioEngine()
    let input = engine.inputNode
    let format = input.outputFormat(forBus: 0)
    guard format.sampleRate > 0, format.channelCount > 0 else { return "error: no microphone input is available" }
    input.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in request.append(buffer) }
    engine.prepare()
    do {
        try engine.start()
    } catch {
        input.removeTap(onBus: 0)
        return "error: could not start the microphone: \(error.localizedDescription)"
    }

    let lock = NSLock()
    var heard = ""
    var lastChange = Date()
    var done = false
    var failure: String?
    let task = recognizer.recognitionTask(with: request) { result, error in
        lock.lock()
        defer { lock.unlock() }
        if let result {
            let text = result.bestTranscription.formattedString
            if text != heard { heard = text; lastChange = Date() }
            if result.isFinal { done = true }
        }
        if let error, heard.isEmpty {
            let code = (error as NSError).code
            // 1110 = no speech detected: an answer, not a failure.
            if code != 1110 { failure = error.localizedDescription }
            done = true
        } else if error != nil {
            done = true
        }
    }
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        usleep(100_000)
        lock.lock()
        let finished = done
        let quietFor = Date().timeIntervalSince(lastChange)
        let anything = !heard.isEmpty
        lock.unlock()
        if finished || UserStop.shared.isStopped { break }
        // The person stopped talking.
        if anything && quietFor > 1.5 { break }
    }
    engine.stop()
    input.removeTap(onBus: 0)
    request.endAudio()
    let settle = Date().addingTimeInterval(1)
    while Date() < settle {
        lock.lock()
        let finished = done
        lock.unlock()
        if finished { break }
        usleep(50_000)
    }
    task.cancel()
    lock.lock()
    let text = heard.trimmingCharacters(in: .whitespacesAndNewlines)
    let problem = failure
    lock.unlock()
    if UserStop.shared.isStopped { return UserStop.refusal }
    if !text.isEmpty { return "heard: \"\(text)\"" }
    if let problem { return "error: speech recognition failed: \(problem)" }
    return "heard nothing within \(Int(timeout.rounded())) s"
}
