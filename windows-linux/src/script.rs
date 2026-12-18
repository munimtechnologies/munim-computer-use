//! run_script: a short JavaScript program that calls this server's tools.
//!
//! The program runs in QuickJS (rquickjs) on its own thread, with nothing but
//! the language itself plus `call(tool, args)` and `log(...)`: no modules, no
//! files, no network, no processes. `call` hands each tool call back to the
//! server thread over a channel, where it runs through `call_tool` with every
//! check a direct call gets, so a script can do nothing a model could not do
//! one call at a time. A time limit and the user's Escape-twice stop interrupt
//! the program wherever it is, loops included.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const DEFAULT_MAX_CALLS: u32 = 100;
pub const MAX_MAX_CALLS: u32 = 1000;
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const MIN_TIMEOUT_MS: u64 = 100;
pub const MAX_TIMEOUT_MS: u64 = 120_000;
/// The longest script accepted, in characters.
pub const MAX_SCRIPT: usize = 100_000;
const MAX_LOG_LINES: usize = 200;
const MAX_LOG_LINE: usize = 2000;
const MAX_RETURNED: usize = 20_000;
const MAX_IMAGES: usize = 4;
/// Memory one script may use.
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;

/// Tools a script may not call.
pub fn forbidden(tool: &str) -> bool {
    matches!(tool, "run_script" | "run_steps" | "start_recording" | "stop_recording")
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScriptRequest {
    pub script: String,
    pub max_calls: u32,
    pub timeout: Duration,
}

impl ScriptRequest {
    pub fn parse(args: &Value) -> Result<Self, String> {
        let script = args
            .get("script")
            .and_then(Value::as_str)
            .filter(|script| !script.trim().is_empty())
            .ok_or("missing required argument 'script'")?;
        if script.chars().count() > MAX_SCRIPT {
            return Err(format!("script is longer than {MAX_SCRIPT} characters"));
        }
        let max_calls = match args.get("max_calls").filter(|value| !value.is_null()) {
            None => DEFAULT_MAX_CALLS,
            Some(value) => match value.as_u64() {
                Some(n) if (1..=u64::from(MAX_MAX_CALLS)).contains(&n) => n as u32,
                _ => return Err(format!("max_calls must be an integer from 1 to {MAX_MAX_CALLS}")),
            },
        };
        let timeout_ms = match args.get("timeout_ms").filter(|value| !value.is_null()) {
            None => DEFAULT_TIMEOUT_MS,
            Some(value) => match value.as_u64() {
                Some(n) if (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&n) => n,
                _ => return Err(format!("timeout_ms must be an integer from {MIN_TIMEOUT_MS} to {MAX_TIMEOUT_MS}")),
            },
        };
        Ok(Self { script: script.to_string(), max_calls, timeout: Duration::from_millis(timeout_ms) })
    }
}

/// What the script thread asks of the server thread.
enum Ask {
    Call(String, Value),
    Log(String),
    Done(Ending),
}

/// How a script ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Ending {
    /// It returned this JSON (None: returned nothing).
    Returned(Option<String>),
    /// It threw, or was interrupted; the message.
    Threw(String),
}

/// What run_script reports.
#[derive(Debug, Default)]
pub struct Outcome {
    pub calls: u32,
    pub ms: u128,
    pub logs: Vec<String>,
    pub returned: Option<String>,
    pub threw: Option<String>,
    pub images: Vec<Value>,
}

impl Outcome {
    /// The tool result: a summary line, the log, the returned value, images.
    pub fn into_result(self) -> Value {
        let mut summary = format!(
            "ran script: {} tool call{} in {} ms",
            self.calls,
            if self.calls == 1 { "" } else { "s" },
            self.ms
        );
        if let Some(message) = &self.threw {
            summary.push_str(&format!("; threw: {message}"));
        }
        let mut content = vec![json!({ "type": "text", "text": summary })];
        if !self.logs.is_empty() {
            content.push(json!({ "type": "text", "text": format!("log:\n{}", self.logs.join("\n")) }));
        }
        if let Some(returned) = &self.returned {
            let shown = if returned.chars().count() > MAX_RETURNED {
                format!("{}… ({} characters, cut)", returned.chars().take(MAX_RETURNED).collect::<String>(), returned.chars().count())
            } else {
                returned.clone()
            };
            content.push(json!({ "type": "text", "text": format!("returned: {shown}") }));
        }
        content.extend(self.images);
        json!({ "isError": self.threw.is_some(), "content": content })
    }
}

/// Keep a log line within bounds; past the limit only the count grows.
fn push_log(logs: &mut Vec<String>, dropped: &mut usize, line: String) {
    if logs.len() >= MAX_LOG_LINES {
        *dropped += 1;
        return;
    }
    let line = if line.chars().count() > MAX_LOG_LINE {
        format!("{}…", line.chars().take(MAX_LOG_LINE).collect::<String>())
    } else {
        line
    };
    logs.push(line);
}

/// The JavaScript every script runs inside: `call` and `log` over the two
/// native functions, then the script as a function body.
fn program(script: &str) -> String {
    format!(
        r#"(() => {{
  const __native_call = globalThis.__call, __native_log = globalThis.__log;
  delete globalThis.__call; delete globalThis.__log;
  globalThis.call = (name, args) => {{
    const reply = JSON.parse(__native_call(String(name), JSON.stringify(args === undefined || args === null ? {{}} : args)));
    if (reply.thrown !== undefined) throw new Error(reply.thrown);
    return reply.result;
  }};
  globalThis.log = (...parts) => {{
    __native_log(parts.map((part) => typeof part === 'string' ? part : JSON.stringify(part)).join(' '));
  }};
}})();
const __returned = (function () {{
{script}
}})();
if (__returned instanceof Promise) throw new Error('run_script runs synchronously: call() returns its result directly, so do not use async or await');
__returned === undefined ? undefined : JSON.stringify(__returned);
"#
    )
}

/// Run a script. `run_tool` performs one tool call on the server thread and
/// returns its full result.
pub fn run(request: &ScriptRequest, mut run_tool: impl FnMut(&str, &Value) -> Value) -> Outcome {
    let started = Instant::now();
    let deadline = started + request.timeout;
    let abort = Arc::new(AtomicBool::new(false));
    let (ask_tx, ask_rx) = mpsc::channel::<Ask>();
    let (reply_tx, reply_rx) = mpsc::channel::<String>();
    let code = program(&request.script);
    let thread_abort = abort.clone();
    let spawned = std::thread::Builder::new().name("munim-run-script".into()).stack_size(8 * 1024 * 1024).spawn(move || {
        let ending = evaluate(&code, deadline, thread_abort, ask_tx.clone(), reply_rx);
        let _ = ask_tx.send(Ask::Done(ending));
    });
    let mut outcome = Outcome::default();
    if let Err(error) = spawned {
        outcome.threw = Some(format!("could not start the script: {error}"));
        return outcome;
    }
    let known = known_tools();
    let mut dropped_logs = 0usize;
    loop {
        // The engine interrupts itself at the deadline; this is the backstop
        // for a thread that never comes back.
        let wait = deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(5);
        let ask = match ask_rx.recv_timeout(wait) {
            Ok(ask) => ask,
            Err(_) => {
                abort.store(true, Ordering::SeqCst);
                outcome.threw = Some(format!("stopped after {} ms (timeout_ms)", started.elapsed().as_millis()));
                break;
            }
        };
        match ask {
            Ask::Log(line) => push_log(&mut outcome.logs, &mut dropped_logs, line),
            Ask::Call(name, args) => {
                let reply = if crate::user_stop::stopped() {
                    abort.store(true, Ordering::SeqCst);
                    json!({ "thrown": crate::user_stop::STOPPED_TEXT.trim_start_matches("error: ") })
                } else if forbidden(&name) {
                    json!({ "thrown": format!("run_script cannot call {name}") })
                } else if !known.iter().any(|tool| tool == &name) {
                    json!({ "thrown": format!("unknown tool '{name}'") })
                } else if outcome.calls >= request.max_calls {
                    json!({ "thrown": format!("max_calls ({}) reached", request.max_calls) })
                } else {
                    outcome.calls += 1;
                    let result = run_tool(&name, &args);
                    let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);
                    let items = result.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
                    let text: Vec<&str> = items
                        .iter()
                        .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|item| item.get("text").and_then(Value::as_str))
                        .collect();
                    for image in items.iter().filter(|item| item.get("type").and_then(Value::as_str) == Some("image")) {
                        outcome.images.push(image.clone());
                        if outcome.images.len() > MAX_IMAGES {
                            outcome.images.remove(0);
                        }
                    }
                    json!({ "result": { "text": text.join("\n"), "isError": is_error } })
                };
                if reply_tx.send(reply.to_string()).is_err() {
                    break;
                }
            }
            Ask::Done(ending) => {
                match ending {
                    Ending::Returned(value) => outcome.returned = value,
                    Ending::Threw(message) => {
                        let timed_out = Instant::now() >= deadline;
                        outcome.threw = Some(if crate::user_stop::stopped() {
                            crate::user_stop::STOPPED_TEXT.trim_start_matches("error: ").to_string()
                        } else if timed_out && message.contains("interrupted") {
                            format!("stopped after {} ms (timeout_ms)", started.elapsed().as_millis())
                        } else {
                            message
                        });
                    }
                }
                break;
            }
        }
    }
    if dropped_logs > 0 {
        outcome.logs.push(format!("… {dropped_logs} more log line{} not kept", if dropped_logs == 1 { "" } else { "s" }));
    }
    outcome.ms = started.elapsed().as_millis();
    outcome
}

fn known_tools() -> Vec<String> {
    match crate::tools::tool_defs() {
        Value::Array(defs) => defs
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// Run the program in a fresh QuickJS runtime on this thread.
fn evaluate(
    code: &str,
    deadline: Instant,
    abort: Arc<AtomicBool>,
    asks: mpsc::Sender<Ask>,
    replies: mpsc::Receiver<String>,
) -> Ending {
    use rquickjs::{CatchResultExt, Context, Function, Runtime};
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => return Ending::Threw(format!("could not start the script engine: {error}")),
    };
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(1024 * 1024);
    let interrupt = abort.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        interrupt.load(Ordering::SeqCst) || Instant::now() >= deadline || crate::user_stop::stopped()
    })));
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => return Ending::Threw(format!("could not start the script engine: {error}")),
    };
    let replies = std::rc::Rc::new(replies);
    context.with(|ctx| {
        let call_asks = asks.clone();
        let call_replies = replies.clone();
        let call = Function::new(ctx.clone(), move |name: String, args: String| -> String {
            let args: Value = serde_json::from_str(&args).unwrap_or(json!({}));
            if call_asks.send(Ask::Call(name, args)).is_err() {
                return json!({ "thrown": "the server stopped the script" }).to_string();
            }
            call_replies
                .recv()
                .unwrap_or_else(|_| json!({ "thrown": "the server stopped the script" }).to_string())
        });
        let log_asks = asks.clone();
        let log = Function::new(ctx.clone(), move |line: String| {
            let _ = log_asks.send(Ask::Log(line));
        });
        let globals = ctx.globals();
        let installed = call
            .and_then(|call| globals.set("__call", call))
            .and_then(|_| log)
            .and_then(|log| globals.set("__log", log));
        if let Err(error) = installed {
            return Ending::Threw(format!("could not start the script engine: {error}"));
        }
        match ctx.eval::<Option<String>, _>(code.as_bytes().to_vec()).catch(&ctx) {
            Ok(value) => Ending::Returned(value),
            Err(error) => Ending::Threw(describe_error(&error.to_string())),
        }
    })
}

/// A thrown value as one line: "Error: boom", without QuickJS's stack.
pub fn describe_error(raw: &str) -> String {
    let first = raw.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("error");
    let first = first.strip_prefix("Error: Error: ").map(|rest| format!("Error: {rest}")).unwrap_or_else(|| first.to_string());
    if first.chars().count() > 500 { format!("{}…", first.chars().take(500).collect::<String>()) } else { first }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> Value {
        json!({ "isError": false, "content": [{ "type": "text", "text": text }] })
    }

    fn texts(result: &Value) -> Vec<String> {
        result["content"].as_array().unwrap().iter().filter_map(|item| item["text"].as_str().map(str::to_string)).collect()
    }

    #[test]
    fn arguments_are_checked() {
        assert!(ScriptRequest::parse(&json!({})).unwrap_err().contains("script"));
        let request = ScriptRequest::parse(&json!({ "script": "return 1" })).unwrap();
        assert_eq!((request.max_calls, request.timeout), (100, Duration::from_secs(30)));
        assert!(ScriptRequest::parse(&json!({ "script": "x", "max_calls": 0 })).is_err());
        assert!(ScriptRequest::parse(&json!({ "script": "x", "max_calls": 1001 })).is_err());
        assert!(ScriptRequest::parse(&json!({ "script": "x", "timeout_ms": 50 })).is_err());
        assert!(ScriptRequest::parse(&json!({ "script": "x", "timeout_ms": 120001 })).is_err());
    }

    #[test]
    fn a_script_calls_tools_logs_and_returns() {
        let request = ScriptRequest::parse(&json!({ "script":
            "const out = []; for (let i = 0; i < 3; i++) { const r = call('wait', { seconds: i }); out.push(r.text); } \
             log('done', { n: out.length }); return { out, err: call('clipboard_read').isError };" })).unwrap();
        let mut seen = Vec::new();
        let outcome = run(&request, |name, args| {
            seen.push((name.to_string(), args.clone()));
            if name == "clipboard_read" { json!({ "isError": true, "content": [{ "type": "text", "text": "no" }] }) } else { ok(&format!("waited {}", args["seconds"])) }
        });
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[1], ("wait".to_string(), json!({ "seconds": 1 })));
        let result = outcome.into_result();
        assert_eq!(result["isError"], json!(false));
        let lines = texts(&result);
        assert!(lines[0].starts_with("ran script: 4 tool calls in"), "{lines:?}");
        assert_eq!(lines[1], "log:\ndone {\"n\":3}");
        assert_eq!(lines[2], "returned: {\"out\":[\"waited 0\",\"waited 1\",\"waited 2\"],\"err\":true}");
    }

    #[test]
    fn limits_and_forbidden_tools_throw_into_the_script() {
        let request = ScriptRequest::parse(&json!({ "script": "for (;;) call('wait', {});", "max_calls": 3 })).unwrap();
        let outcome = run(&request, |_, _| ok("ok"));
        assert_eq!(outcome.calls, 3);
        assert_eq!(outcome.threw.as_deref(), Some("Error: max_calls (3) reached"));
        let request = ScriptRequest::parse(&json!({ "script": "try { call('run_steps', {}) } catch (e) { return e.message }" })).unwrap();
        assert_eq!(run(&request, |_, _| ok("ok")).returned.as_deref(), Some("\"run_script cannot call run_steps\""));
        let request = ScriptRequest::parse(&json!({ "script": "call('no_such_tool')" })).unwrap();
        assert_eq!(run(&request, |_, _| ok("ok")).threw.as_deref(), Some("Error: unknown tool 'no_such_tool'"));
    }

    #[test]
    fn an_endless_loop_is_stopped_at_the_deadline() {
        let request = ScriptRequest::parse(&json!({ "script": "while (true) {}", "timeout_ms": 300 })).unwrap();
        let started = Instant::now();
        let outcome = run(&request, |_, _| ok("ok"));
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        assert!(outcome.threw.as_deref().unwrap().starts_with("stopped after"), "{:?}", outcome.threw);
        assert_eq!(outcome.into_result()["isError"], json!(true));
    }

    #[test]
    fn errors_and_sandbox() {
        let thrown = run(&ScriptRequest::parse(&json!({ "script": "throw new Error('boom')" })).unwrap(), |_, _| ok("ok"));
        assert_eq!(thrown.threw.as_deref(), Some("Error: boom"));
        let syntax = run(&ScriptRequest::parse(&json!({ "script": "return (" })).unwrap(), |_, _| ok("ok"));
        assert!(syntax.threw.is_some());
        let sandbox = run(
            &ScriptRequest::parse(&json!({ "script": "return [typeof require, typeof fetch, typeof process, typeof __call, typeof std, typeof os]" })).unwrap(),
            |_, _| ok("ok"),
        );
        assert_eq!(sandbox.returned.as_deref(), Some("[\"undefined\",\"undefined\",\"undefined\",\"undefined\",\"undefined\",\"undefined\"]"));
        let nothing = run(&ScriptRequest::parse(&json!({ "script": "log(1)" })).unwrap(), |_, _| ok("ok"));
        assert_eq!(nothing.returned, None);
        let asynced = run(&ScriptRequest::parse(&json!({ "script": "return (async () => 1)()" })).unwrap(), |_, _| ok("ok"));
        assert!(asynced.threw.unwrap().contains("synchronously"));
    }

    #[test]
    fn images_are_kept_newest_four() {
        let request = ScriptRequest::parse(&json!({ "script": "for (let i = 0; i < 6; i++) call('screenshot', {display: 0})" })).unwrap();
        let mut n = 0;
        let outcome = run(&request, |_, _| {
            n += 1;
            json!({ "isError": false, "content": [{ "type": "text", "text": "shot" }, { "type": "image", "data": n.to_string(), "mimeType": "image/png" }] })
        });
        let data: Vec<&str> = outcome.images.iter().map(|image| image["data"].as_str().unwrap()).collect();
        assert_eq!(data, ["3", "4", "5", "6"]);
    }
}
