import Foundation
import JavaScriptCore

// run_script: a short JavaScript program that calls this server's tools.
//
// Loops and branches ("retry until it appears", "walk every row") otherwise
// cost a model round trip each. The script runs in a bare JavaScriptCore
// context with no file, network or process access: its only way out is
// call(tool, args), which goes through `callTool`, so every call gets exactly
// the checks a direct call gets (site and app rules, the Escape stop, ...).
// Same rules and wording as the Rust server's run_script (QuickJS there).

/// Tools a script may not call: they would nest batches or change recording.
let scriptForbiddenTools: Set<String> = ["run_script", "run_steps", "start_recording", "stop_recording"]

private let scriptLogLines = 200
private let scriptLogChars = 2000
private let scriptReturnChars = 20000
private let scriptImagesKept = 4

// JSContextGroupSetExecutionTimeLimit is exported by JavaScriptCore but only
// declared in a private header; looked up at run time, and skipped if absent
// (call() still enforces the deadline between calls).
private typealias SetTimeLimit = @convention(c) (
    OpaquePointer?, Double, (@convention(c) (OpaquePointer?, UnsafeMutableRawPointer?) -> Bool)?, UnsafeMutableRawPointer?
) -> Void
private let setExecutionTimeLimit: SetTimeLimit? = {
    guard let handle = dlopen("/System/Library/Frameworks/JavaScriptCore.framework/JavaScriptCore", RTLD_NOW),
          let symbol = dlsym(handle, "JSContextGroupSetExecutionTimeLimit") else { return nil }
    return unsafeBitCast(symbol, to: SetTimeLimit.self)
}()

func runScript(_ args: [String: Any]) -> [String: Any] {
    guard let script = args["script"] as? String, !script.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
        return textResult("error: missing required argument 'script'", isError: true)
    }
    if script.count > 100_000 { return textResult("error: script is longer than 100000 characters", isError: true) }
    var maxCalls = 100
    if let raw = args["max_calls"], !(raw is NSNull) {
        guard let value = raw as? Int, (1...1000).contains(value) else {
            return textResult("error: max_calls must be an integer from 1 to 1000", isError: true)
        }
        maxCalls = value
    }
    var timeoutMs = 30000
    if let raw = args["timeout_ms"], !(raw is NSNull) {
        guard let value = raw as? Int, (100...120_000).contains(value) else {
            return textResult("error: timeout_ms must be an integer from 100 to 120000", isError: true)
        }
        timeoutMs = value
    }

    guard let context = JSContext() else { return textResult("error: could not create a JavaScript context", isError: true) }
    let started = Date()
    let deadline = started.addingTimeInterval(Double(timeoutMs) / 1000)
    var calls = 0
    var logs: [String] = []
    var droppedLogs = 0
    var images: [[String: Any]] = []
    var stopReason: String?

    // Remove what a bare context still offers beyond the language itself.
    for name in ["setTimeout", "setInterval", "fetch", "XMLHttpRequest", "require", "process"] {
        context.globalObject.deleteProperty(name)
    }

    let describe: (JSValue) -> String = { value in
        if value.isString { return value.toString() ?? "" }
        if value.isUndefined { return "undefined" }
        if value.isNull { return "null" }
        if value.isObject, let json = context.objectForKeyedSubscript("JSON")?.invokeMethod("stringify", withArguments: [value]),
           json.isString {
            return json.toString() ?? ""
        }
        return value.toString() ?? ""
    }

    let log: @convention(block) () -> Void = {
        let parts = (JSContext.currentArguments() as? [JSValue] ?? []).map(describe)
        if logs.count >= scriptLogLines { droppedLogs += 1; return }
        var line = parts.joined(separator: " ")
        if line.count > scriptLogChars { line = String(line.prefix(scriptLogChars)) + "…" }
        logs.append(line)
    }
    context.setObject(log, forKeyedSubscript: "log" as NSString)

    let call: @convention(block) (JSValue, JSValue) -> JSValue = { nameValue, argsValue in
        let throwError: (String) -> JSValue = { message in
            context.exception = JSValue(newErrorFromMessage: message, in: context)
            return JSValue(undefinedIn: context)
        }
        guard nameValue.isString, let name = nameValue.toString() else {
            return throwError("call(tool, args): tool must be a tool name")
        }
        if UserStop.shared.isStopped {
            stopReason = UserStop.refusal
            return throwError(UserStop.refusal)
        }
        if Date() >= deadline {
            stopReason = "stopped after \(timeoutMs) ms (timeout_ms)"
            return throwError("timeout_ms (\(timeoutMs)) reached")
        }
        if scriptForbiddenTools.contains(name) { return throwError("run_script cannot call \(name)") }
        guard advertisedToolDefs().contains(where: { ($0["name"] as? String) == name }) else {
            return throwError("unknown tool '\(name)'")
        }
        if calls >= maxCalls { return throwError("max_calls (\(maxCalls)) reached") }
        calls += 1
        var toolArgs: [String: Any] = [:]
        if !argsValue.isUndefined && !argsValue.isNull {
            guard argsValue.isObject, let dict = argsValue.toDictionary() as? [String: Any] else {
                return throwError("call(\(name), args): args must be an object")
            }
            toolArgs = dict
        }
        let result = callTool(name, toolArgs)
        let items = result["content"] as? [[String: Any]] ?? []
        let text = items.filter { ($0["type"] as? String) == "text" }.compactMap { $0["text"] as? String }.joined(separator: "\n")
        for image in items where (image["type"] as? String) == "image" {
            images.append(image)
            if images.count > scriptImagesKept { images.removeFirst() }
        }
        return JSValue(object: ["text": text, "isError": (result["isError"] as? Bool) == true], in: context)
    }
    context.setObject(call, forKeyedSubscript: "call" as NSString)

    var thrown: String?
    context.exceptionHandler = { _, exception in
        thrown = exception.map(describeException) ?? "error"
    }
    if let setExecutionTimeLimit {
        setExecutionTimeLimit(JSContextGetGroup(context.jsGlobalContextRef), Double(timeoutMs) / 1000, nil, nil)
    }
    let value = context.evaluateScript("(function () {\n\(script)\n})()")
    let elapsed = Int(Date().timeIntervalSince(started) * 1000)
    if thrown != nil, stopReason == nil, elapsed >= timeoutMs - 5 {
        stopReason = "stopped after \(timeoutMs) ms (timeout_ms)"
    }

    var summary = "ran script: \(calls) tool call\(calls == 1 ? "" : "s") in \(elapsed) ms"
    if let stopReason {
        summary += "; \(stopReason)"
    } else if let thrown {
        summary += "; threw: \(thrown)"
    }
    var content: [[String: Any]] = [["type": "text", "text": summary]]
    if !logs.isEmpty {
        var text = "log:\n" + logs.joined(separator: "\n")
        if droppedLogs > 0 { text += "\n(\(droppedLogs) more log lines dropped)" }
        content.append(["type": "text", "text": text])
    }
    if thrown == nil, let value, !value.isUndefined {
        var json = describe(value)
        if value.isString, let quoted = context.objectForKeyedSubscript("JSON")?.invokeMethod("stringify", withArguments: [value]) {
            json = quoted.toString() ?? json
        }
        if json.count > scriptReturnChars { json = String(json.prefix(scriptReturnChars)) + "…" }
        content.append(["type": "text", "text": "returned: \(json)"])
    }
    content.append(contentsOf: images)
    return ["content": content, "isError": thrown != nil || stopReason != nil]
}

private func describeException(_ exception: JSValue) -> String {
    let message = exception.objectForKeyedSubscript("message")
    if let message, message.isString, let text = message.toString(), !text.isEmpty {
        let name = exception.objectForKeyedSubscript("name")?.toString() ?? "Error"
        let line = exception.objectForKeyedSubscript("line")
        let at = line.map { $0.isNumber ? " (line \(max(1, Int($0.toInt32()) - 1)))" : "" } ?? ""
        return "\(name): \(text)\(at)"
    }
    return exception.toString() ?? "error"
}
