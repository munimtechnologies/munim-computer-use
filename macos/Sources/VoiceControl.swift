import AVFoundation
import Foundation
import Speech

// voice_control: the person drives the session by speaking.
//
// listen on its own opens the microphone for one answer. Here it stays open
// between calls, so nothing said while the agent works is lost: listen hands
// over what was said, and anything said during another tool is added to that
// tool's result. "Stop" on its own refuses every action at once, until the
// agent listens again; "stop listening" closes the microphone, whatever the
// agent does. Nothing is heard while speak is talking, so the agent does not
// take its own voice for the person's. Same rules and wording as
// windows-linux/src/voice_control.rs.

struct Heard: Equatable {
    let text: String
    let unsure: Bool

    /// One utterance, for a reply.
    var quoted: String { "\"\(text)\"" + (unsure ? " (not sure of these words — ask before acting on them)" : "") }
}

/// What one utterance means to the server itself.
enum SpokenMeaning: Equatable {
    case words
    /// Stop acting now.
    case stop
    /// Close the microphone.
    case off
    /// Not meant for the agent: it lacks the wake word.
    case ignored
}

enum Spoken {
    /// Whole utterances that stop the agent, as `plain` writes them.
    static let stop: Set<String> = [
        "stop", "stop it", "stop that", "stop now", "cancel", "cancel that",
        "stopp", "halt", "anhalten", "abbrechen", "para", "detente", "alto", "cancela", "arrête", "arrêtez", "annule",
        "止めて", "ストップ", "停止", "停", "取消",
    ]
    /// The same for closing the microphone.
    static let off: Set<String> = [
        "stop listening", "stop voice control", "turn off voice control", "voice control off", "end voice control",
        "nicht mehr zuhören", "deja de escuchar", "arrête d'écouter",
    ]
    /// Words people put around "stop", and "to", which recognizers hear before it.
    static let around: Set<String> = ["to", "uh", "um", "oh", "ok", "okay", "no", "please", "hey", "now", "just", "wait", "and"]

    /// Whether `said` is one of `phrases`, give or take `around`.
    static func isOne(_ said: String, of phrases: Set<String>) -> Bool {
        if phrases.contains(said) { return true }
        var words = said.split(separator: " ").map(String.init)[...]
        while let first = words.first, around.contains(first) { words.removeFirst() }
        while let last = words.last, around.contains(last) { words.removeLast() }
        return phrases.contains(words.joined(separator: " "))
    }

    /// Lower case, without punctuation around words or doubled spaces.
    static func plain(_ text: String) -> String {
        text.lowercased().replacingOccurrences(of: "’", with: "'")
            .split(whereSeparator: \.isWhitespace)
            .map { $0.trimmingCharacters(in: CharacterSet.alphanumerics.inverted) }
            .filter { !$0.isEmpty }
            .joined(separator: " ")
    }

    /// What `text` means, and the words to hand over: without the wake word
    /// when one is set. Stopping never needs it.
    static func understand(_ text: String, wake: String?) -> (SpokenMeaning, String) {
        let said = plain(text)
        let wake = wake.map(plain).flatMap { $0.isEmpty ? nil : $0 }
        var afterWake: String?
        if let wake, said == wake || said.hasPrefix(wake + " ") {
            afterWake = String(said.dropFirst(wake.count)).trimmingCharacters(in: .whitespaces)
        }
        let command = afterWake ?? said
        let whole = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if isOne(command, of: off) { return (.off, whole) }
        if isOne(command, of: stop) { return (.stop, whole) }
        guard let wake else { return (.words, whole) }
        guard let afterWake, !afterWake.isEmpty else { return (.ignored, "") }
        // As it was said, minus as many words as the wake word has.
        let words = wake.split(separator: " ").count
        return (.words, whole.split(whereSeparator: \.isWhitespace).dropFirst(words).joined(separator: " "))
    }
}

final class VoiceControl: @unchecked Sendable {
    static let shared = VoiceControl()

    /// The microphone closes after this long without a tool call.
    static let idleOff: TimeInterval = 300
    /// The person has finished once it has been quiet for this long, or for
    /// this long after a word that stops the agent.
    static let pause: TimeInterval = 0.9
    static let pauseAfterStop: TimeInterval = 0.4
    /// Sound from just before speech was noticed: its first consonant is quiet.
    static let lead: TimeInterval = 0.6
    /// An utterance is cut here, such as when a noise never ends.
    static let longest: TimeInterval = 25
    /// Without quiet, an utterance is over when its words stay the same this long.
    static let settled: TimeInterval = 3
    /// How long the recognizer may take to finish an utterance that has ended.
    static let patience: TimeInterval = 6
    /// Below this the recognizer was guessing.
    static let unsure: Float = 0.4
    /// What waits for the agent at most; the oldest goes first.
    static let maxWaiting = 20

    private let lock = NSCondition()
    private var on = false
    /// Which session is on; a callback left from an earlier one is ignored.
    private var session = 0
    private var wake: String?
    private var waiting: [Heard] = []
    /// listen is waiting right now, so "stop" is an answer, not a stop.
    private var listening = false
    /// Why the microphone closed by itself, until the agent is told.
    private var closed: String?

    private var recognizer: SFSpeechRecognizer?
    private var engine: AVAudioEngine?
    /// Sound that has arrived and `watch` has not looked at yet.
    private var arriving: [AVAudioPCMBuffer] = []
    /// The latest quiet, up to `lead`.
    private var before: [AVAudioPCMBuffer] = []
    /// How loud the room is without speech.
    private var room: Float = 0
    private var speaking: Utterance?
    /// Ended, waiting for the recognizer's last word; in the order spoken.
    private var finishing: [Utterance] = []
    private var muted = false

    var isOn: Bool { lock.withLock { on } }

    // MARK: The tool

    func run(_ args: [String: Any]) -> String {
        let action = args["action"] as? String
        guard action == "start" || action == "stop" else { return "error: action must be start or stop" }
        let word = (args["wake_word"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !word.isEmpty, word.count > 40 || Spoken.plain(word).isEmpty {
            return "error: wake_word must be a word or a short phrase"
        }
        let wasOn = isOn
        close(session: lock.withLock { session }, why: nil)
        if action == "stop" {
            lock.withLock {
                waiting = []
                closed = nil
            }
            return wasOn ? "voice control is off, and the microphone is closed" : "voice control was not on"
        }
        return start(language: args["language"] as? String, wake: word.isEmpty ? nil : word)
    }

    private func start(language: String?, wake: String?) -> String {
        // One that is still talking would be the first thing heard.
        Speaker.shared.stop()
        let code = language?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let locale = code.isEmpty ? Locale.current : Locale(identifier: code.replacingOccurrences(of: "_", with: "-"))
        guard let recognizer = SFSpeechRecognizer(locale: locale) else {
            return "error: there is no speech recognizer for \(locale.identifier) on this Mac"
        }
        // A recording in place of the microphone, for tests.
        let file = Identity.current.tunable("VOICE_FILE").flatMap { $0.isEmpty ? nil : $0 }
        if let problem = ListenPermissions.ensure(microphone: file == nil) { return problem }
        guard recognizer.isAvailable else { return "error: speech recognition is not available right now" }
        // The microphone stays open, so what it hears must not leave the Mac.
        guard recognizer.supportsOnDeviceRecognition else {
            return "error: this Mac cannot recognize \(locale.identifier) on the device, which voice control needs; "
                + "add the language in System Settings → Keyboard → Dictation, or use listen for single answers"
        }
        let current: Int = lock.withLock {
            session += 1
            on = true
            self.wake = wake
            waiting = []
            closed = nil
            muted = false
            self.recognizer = recognizer
            arriving = []
            before = []
            room = 0
            return session
        }
        if let file {
            play(file, session: current)
        } else if let problem = openMicrophone() {
            close(session: current, why: nil)
            return problem
        }
        spawnBlockingThread("voice-control") { [weak self] in self?.watch(session: current) }
        let name = locale.identifier.replacingOccurrences(of: "_", with: "-")
        let only = wake.map { " Only what starts with \"\($0)\" is passed on." } ?? ""
        return "voice control is on (\(name)): the microphone stays open.\(only) Now take instructions by voice: say you are ready "
            + "with speak, call listen, do what was asked, say the result in a few words with speak, and call listen again; keep going "
            + "until the person ends it. What they say while you work is added to that tool's result. \"Stop\" refuses your actions until "
            + "you listen again, and \"stop listening\" ends voice control. A microphone also picks up videos and other people, so ask "
            + "before anything that cannot be undone. Call voice_control with action stop when you are done."
    }

    /// listen while voice control is on: what was said since the agent last
    /// heard, or the next thing said. nil when voice control is off.
    func listen(_ seconds: Double) -> String? {
        lock.lock()
        defer { lock.unlock() }
        guard on || !waiting.isEmpty || closed != nil else { return nil }
        // Listening is what a spoken stop asks for.
        UserStop.shared.voiceStop(false)
        let deadline = Date().addingTimeInterval(seconds)
        listening = true
        while on, waiting.isEmpty, !UserStop.shared.isStopped, Date() < deadline {
            _ = lock.wait(until: Date().addingTimeInterval(0.05))
        }
        listening = false
        let heard = waiting
        waiting = []
        let end = closed.map { "voice control is off: \($0)" }
        closed = nil
        if !heard.isEmpty { return "heard: " + Self.quoted(heard) + (end.map { "\n" + $0 } ?? "") }
        if let end { return end }
        if UserStop.shared.isStopped { return UserStop.refusal }
        return "heard nothing within \(Int(seconds.rounded())) s; voice control is still on — call listen again to keep waiting"
    }

    /// What was said while another tool ran, to add to its result.
    func saidMeanwhile(_ tool: String) -> String? {
        if tool == "listen" || tool == "voice_control" { return nil }
        lock.lock()
        defer { lock.unlock() }
        var lines: [String] = []
        if !waiting.isEmpty { lines.append("the person said while you were working: " + Self.quoted(waiting)) }
        if let closed { lines.append("voice control is off: \(closed)") }
        waiting = []
        closed = nil
        return lines.isEmpty ? nil : lines.joined(separator: "\n")
    }

    /// Stop hearing while speak talks, and hear again after.
    func mute(_ muted: Bool) {
        lock.withLock {
            guard on else { return }
            self.muted = muted
        }
    }

    private static func quoted(_ heard: [Heard]) -> String { heard.map(\.quoted).joined(separator: ", then ") }

    // MARK: Hearing

    private func openMicrophone() -> String? {
        let engine = AVAudioEngine()
        let input = engine.inputNode
        let format = input.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else { return "error: no microphone input is available" }
        input.installTap(onBus: 0, bufferSize: 1024, format: format) { [weak self] buffer, _ in self?.take(buffer) }
        engine.prepare()
        do { try engine.start() } catch {
            input.removeTap(onBus: 0)
            return "error: could not start the microphone: \(error.localizedDescription)"
        }
        lock.withLock { self.engine = engine }
        return nil
    }

    /// Queues a copy: the engine reuses its buffers.
    private func take(_ buffer: AVAudioPCMBuffer) {
        guard let from = buffer.floatChannelData, buffer.frameLength > 0,
              let copy = AVAudioPCMBuffer(pcmFormat: buffer.format, frameCapacity: buffer.frameLength),
              let to = copy.floatChannelData else { return }
        copy.frameLength = buffer.frameLength
        let planes = buffer.format.isInterleaved ? 1 : Int(buffer.format.channelCount)
        let samples = Int(buffer.frameLength) * (buffer.format.isInterleaved ? Int(buffer.format.channelCount) : 1)
        for plane in 0..<planes { to[plane].update(from: from[plane], count: samples) }
        lock.withLock { if on, !muted { arriving.append(copy) } }
    }

    /// Plays a recording at the pace it was spoken, then silence.
    private func play(_ path: String, session: Int) {
        spawnBlockingThread("voice-file") { [weak self] in
            guard let file = try? AVAudioFile(forReading: URL(fileURLWithPath: path)) else {
                self?.close(session: session, why: "the recording \(path) could not be read")
                return
            }
            let format = file.processingFormat
            let frames = AVAudioFrameCount(format.sampleRate / 10)
            while let self, self.lock.withLock({ self.on && self.session == session }) {
                guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: frames) else { return }
                if file.framePosition < file.length {
                    guard (try? file.read(into: buffer, frameCount: frames)) != nil else { return }
                } else {
                    buffer.frameLength = frames
                    for channel in 0..<Int(format.channelCount) {
                        buffer.floatChannelData?[channel].update(repeating: 0, count: Int(frames))
                    }
                }
                self.take(buffer)
                usleep(100_000)
            }
        }
    }

    /// One stretch of speech and its recognition. Guarded by `lock`.
    private final class Utterance {
        let request = SFSpeechAudioBufferRecognitionRequest()
        var task: SFSpeechRecognitionTask?
        var words = ""
        var changed = Date()
        var confidence: Float = 1
        /// The loudest it has been.
        var peak: Float = 0
        /// Seconds of sound so far, and of quiet at its end.
        var length: TimeInterval = 0
        var quiet: TimeInterval = 0
        var ended: Date?
        /// The recognizer has said its last word.
        var final = false
    }

    private static func seconds(_ buffer: AVAudioPCMBuffer) -> TimeInterval {
        Double(buffer.frameLength) / buffer.format.sampleRate
    }

    private static func loudness(_ buffer: AVAudioPCMBuffer) -> Float {
        guard let samples = buffer.floatChannelData?[0], buffer.frameLength > 0 else { return 0 }
        var sum: Float = 0
        for index in 0..<Int(buffer.frameLength) { sum += samples[index * buffer.stride] * samples[index * buffer.stride] }
        return (sum / Float(buffer.frameLength)).squareRoot()
    }

    /// Whether a sound may be speech in a room this loud, during speech that has
    /// been as loud as `peak`. On the sensitive side: a noise taken for speech
    /// has no words in it and is dropped, while speech missed here is lost.
    static func isSpeech(_ loudness: Float, room: Float, peak: Float = 0) -> Bool {
        loudness > max(0.001, room * 2, peak * 0.1)
    }

    /// Looks at the next stretch of sound. Call with the lock held.
    ///
    /// Speech is told from silence by its loudness, not by when the recognizer
    /// last changed its words: it can fall seconds behind, and given silence it
    /// gives up and would have to be restarted, missing what is said meanwhile.
    private func hear(_ buffer: AVAudioPCMBuffer) {
        let loudness = Self.loudness(buffer), time = Self.seconds(buffer)
        let speech = Self.isSpeech(loudness, room: room, peak: speaking?.peak ?? 0)
        guard let current = speaking else {
            before.append(buffer)
            guard speech else {
                room = room == 0 ? loudness : room * 0.95 + loudness * 0.05
                while before.count > 1, before.dropFirst().reduce(0, { $0 + Self.seconds($1) }) >= Self.lead { before.removeFirst() }
                return
            }
            begin()
            return
        }
        current.request.append(buffer)
        current.length += time
        current.quiet = speech ? 0 : current.quiet + time
        current.peak = max(current.peak, loudness)
        let stops = Spoken.isOne(Spoken.plain(current.words), of: Spoken.stop.union(Spoken.off))
        // A noisy room may never be quiet, but it adds no words.
        let settled = !current.words.isEmpty && -current.changed.timeIntervalSinceNow > Self.settled
        if current.quiet >= (stops ? Self.pauseAfterStop : Self.pause) || settled {
            end(current)
        } else if current.length >= Self.longest {
            // Never quiet: the room is louder than it was taken to be.
            room = max(room, loudness)
            end(current)
        }
    }

    private func begin() {
        guard let recognizer else { return }
        let utterance = Utterance()
        utterance.request.shouldReportPartialResults = true
        utterance.request.requiresOnDeviceRecognition = true
        // Heard as plain dictation, a short "stop" is easily taken for something else.
        utterance.request.contextualStrings = Array(Spoken.stop.union(Spoken.off)) + (wake.map { [$0] } ?? [])
        for buffer in before { utterance.request.append(buffer) }
        before = []
        speaking = utterance
        utterance.task = recognizer.recognitionTask(with: utterance.request) { [weak self] result, error in
            guard let self else { return }
            self.lock.lock()
            defer { self.lock.unlock() }
            if let result {
                let text = result.bestTranscription.formattedString
                // An update can come back empty after words were heard.
                if !text.isEmpty, text != utterance.words {
                    utterance.words = text
                    utterance.changed = Date()
                }
                let sure = result.bestTranscription.segments.map(\.confidence).filter { $0 > 0 }
                if !sure.isEmpty { utterance.confidence = sure.reduce(0, +) / Float(sure.count) }
            }
            if error != nil || result?.isFinal == true { utterance.final = true }
        }
    }

    private func end(_ utterance: Utterance) {
        utterance.request.endAudio()
        utterance.ended = Date()
        finishing.append(utterance)
        speaking = nil
    }

    /// Cuts sound into utterances, hands over the finished ones in order, and
    /// closes the microphone when idle.
    private func watch(session: Int) {
        while true {
            usleep(30_000)
            lock.lock()
            guard on, self.session == session else {
                lock.unlock()
                return
            }
            let sound = arriving
            arriving = []
            for buffer in sound { hear(buffer) }
            // speak began: what was said before it is complete.
            if muted {
                before = []
                if let speaking { end(speaking) }
            }
            var said: [(String, Float)] = []
            while let first = finishing.first,
                  first.final || -(first.ended ?? Date()).timeIntervalSinceNow > Self.patience {
                finishing.removeFirst()
                first.task?.cancel()
                if !first.words.isEmpty { said.append((first.words, first.confidence)) }
            }
            lock.unlock()
            for (text, confidence) in said { arrived(session: session, text, confidence) }
            if UserStop.shared.quiet(for: Self.idleOff) {
                close(session: session, why: "no tool was called for 5 minutes")
            }
        }
    }

    private func arrived(session: Int, _ text: String, _ confidence: Float) {
        lock.lock()
        guard on, self.session == session else {
            lock.unlock()
            return
        }
        var (meaning, words) = Spoken.understand(text, wake: wake)
        if meaning != .ignored {
            if waiting.count == Self.maxWaiting { waiting.removeFirst() }
            waiting.append(Heard(text: words, unsure: confidence < Self.unsure))
        }
        if meaning == .stop, listening { meaning = .words }
        lock.unlock()
        switch meaning {
        case .stop:
            UserStop.shared.voiceStop(true)
            AgentCursor.shared.hide()
            fputs("munim-computer-use: the user said stop; actions are refused until the agent listens\n", stderr)
        case .off:
            close(session: session, why: "the person turned it off by voice")
        case .words, .ignored:
            break
        }
        lock.withLock { lock.broadcast() }
    }

    /// Closes the microphone if `session` is still the one that is on. `why` is
    /// told to the agent; nil when the agent asked for it.
    private func close(session: Int, why: String?) {
        lock.lock()
        guard on, self.session == session else {
            lock.unlock()
            return
        }
        on = false
        closed = why
        let engine = self.engine
        self.engine = nil
        for utterance in finishing + (speaking.map { [$0] } ?? []) { utterance.task?.cancel() }
        speaking = nil
        finishing = []
        arriving = []
        before = []
        recognizer = nil
        lock.broadcast()
        lock.unlock()
        engine?.stop()
        engine?.inputNode.removeTap(onBus: 0)
        UserStop.shared.voiceStop(false)
    }
}
