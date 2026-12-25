//! start_recording / stop_recording: what the agent did, step by step.
//!
//! While a recording runs, every top-level tools/call is kept with its
//! arguments, result, timing and, for an action that worked, a screenshot of
//! the app or tab it acted on. stop_recording writes steps.json (everything)
//! and replay.json (the actions, as a run_steps list) next to the images.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

/// The longest result text kept per step.
const TEXT_KEEP: usize = 4000;
/// Screenshots are scaled to this width.
pub const SHOT_WIDTH: u32 = 1280;

struct Recorder {
    dir: PathBuf,
    started: String,
    screenshots: bool,
    steps: Vec<Value>,
    shots: usize,
    /// The app named by the most recent call that named one: the window an
    /// element action acted on, for its screenshot.
    last_app: Option<String>,
}

static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Option<Recorder>) -> R) -> R {
    f(&mut RECORDER.lock().unwrap_or_else(|e| e.into_inner()))
}

pub fn is_active() -> bool {
    with(|recorder| recorder.is_some())
}

/// Tools a recording never records (they drive it).
pub fn is_control(tool: &str) -> bool {
    matches!(tool, "start_recording" | "stop_recording")
}

/// start_recording.
pub fn start(args: &Value) -> Result<String, String> {
    if let Some(dir) = with(|recorder| recorder.as_ref().map(|r| r.dir.clone())) {
        return Err(format!("already recording to {}; stop_recording first", dir.display()));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let dir = match args.get("dir").and_then(Value::as_str).map(str::trim).filter(|dir| !dir.is_empty()) {
        Some(dir) => expand_home(dir),
        None => crate::identity::get()
            .support_dir()
            .ok_or("no support directory to record into; pass dir")?
            .join("recordings")
            .join(stamp(now)),
    };
    std::fs::create_dir_all(&dir).map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    let screenshots = args.get("screenshots").and_then(Value::as_bool).unwrap_or(true);
    let text = format!(
        "recording to {}{}. Every tool call from now on is kept until stop_recording",
        dir.display(),
        if screenshots { ", with a screenshot after each action" } else { "" }
    );
    with(|recorder| {
        *recorder = Some(Recorder {
            dir,
            started: iso(now),
            screenshots,
            steps: Vec::new(),
            shots: 0,
            last_app: None,
        })
    });
    Ok(text)
}

/// Where the screenshot after a step comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum ShotTarget {
    /// One of the agent's Chrome tabs.
    Tab(i64),
    /// An app's window, by the name, id or pid the call used.
    App(String),
}

/// Note the app a call named, and say what to capture after it, if anything:
/// an action that succeeded, on a tab or an app we know.
pub fn after_call(tool: &str, args: &Value, is_error: bool) -> Option<ShotTarget> {
    with(|recorder| {
        let recorder = recorder.as_mut()?;
        if let Some(app) = args.get("app").and_then(Value::as_str).filter(|app| !app.trim().is_empty() && *app != "frontmost") {
            recorder.last_app = Some(app.to_string());
        }
        if !recorder.screenshots || is_error || crate::tools::is_read_only(tool) {
            return None;
        }
        shot_target(tool, args, recorder.last_app.as_deref())
    })
}

pub fn shot_target(tool: &str, args: &Value, last_app: Option<&str>) -> Option<ShotTarget> {
    if matches!(tool, "quit_app" | "speak" | "voice_control" | "clipboard_write" | "run_script" | "browser_close_tab" | "browser_close_all_tabs") {
        return None;
    }
    if tool.starts_with("browser_") {
        return args.get("tab_id").and_then(Value::as_i64).map(ShotTarget::Tab);
    }
    let app = args.get("app").and_then(Value::as_str).filter(|app| !app.trim().is_empty()).or(last_app)?;
    Some(ShotTarget::App(app.to_string()))
}

/// Keep one step. `shot` is the image after it (bytes, MIME type), or why
/// there is none.
pub fn record(tool: &str, args: &Value, result: &Value, ms: u128, shot: Option<Result<(Vec<u8>, String), String>>) {
    with(|recorder| {
        let Some(recorder) = recorder.as_mut() else { return };
        let number = recorder.steps.len() + 1;
        let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);
        let mut step = json!({
            "n": number,
            "tool": tool,
            "args": scrub(args),
            "ms": ms as u64,
            "isError": is_error,
            "result": first_text(result),
        });
        match shot {
            Some(Ok((bytes, mime))) => {
                let name = format!("{number:03}-{tool}.{}", if mime.contains("jpeg") { "jpg" } else { "png" });
                match std::fs::write(recorder.dir.join(&name), bytes) {
                    Ok(()) => {
                        recorder.shots += 1;
                        step["screenshot"] = json!(name);
                    }
                    Err(error) => step["screenshotError"] = json!(format!("could not write {name}: {error}")),
                }
            }
            Some(Err(why)) => step["screenshotError"] = json!(why),
            None => {}
        }
        recorder.steps.push(step);
    });
}

/// stop_recording: write the files and say what they hold.
pub fn stop() -> Result<String, String> {
    let Some(recorder) = with(Option::take) else {
        return Err("not recording — start_recording first".into());
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let replay = replay_steps(&recorder.steps);
    let steps = json!({
        "version": crate::SERVER_VERSION,
        "started": recorder.started,
        "stopped": iso(now),
        "steps": recorder.steps,
    });
    write_json(&recorder.dir.join("steps.json"), &steps)?;
    write_json(&recorder.dir.join("replay.json"), &json!({ "steps": replay }))?;
    let count = recorder.steps.len();
    let actions = replay.len();
    let mut line = format!(
        "stopped recording: {count} step{} ({actions} action{}) in {} — steps.json, replay.json, {} screenshot{}",
        plural(count),
        plural(actions),
        recorder.dir.display(),
        recorder.shots,
        plural(recorder.shots)
    );
    if actions > 20 {
        line.push_str(". replay.json holds more than the 20 steps one run_steps call takes: run it in parts");
    }
    Ok(line)
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    std::fs::write(path, text).map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// The actions that worked, in order, as run_steps steps: reads, credential
/// prompts, batches, scripts and the recording's own calls are left out, and
/// so are return_state and state_query, which run_steps gives the batch.
pub fn replay_steps(steps: &[Value]) -> Vec<Value> {
    steps
        .iter()
        .filter(|step| step.get("isError").and_then(Value::as_bool) != Some(true))
        .filter_map(|step| {
            let tool = step.get("tool").and_then(Value::as_str)?;
            if !replayable(tool) {
                return None;
            }
            let mut args = step.get("args").cloned().unwrap_or(json!({}));
            if let Some(map) = args.as_object_mut() {
                map.remove("return_state");
                map.remove("state_query");
            }
            Some(json!({ "tool": tool, "args": args }))
        })
        .collect()
}

fn replayable(tool: &str) -> bool {
    !crate::tools::is_read_only(tool)
        && !matches!(tool, "run_steps" | "run_script" | "browser_request_credentials" | "start_recording" | "stop_recording")
}

/// Arguments as recorded: any field named like a secret is left out.
pub fn scrub(args: &Value) -> Value {
    match args {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !matches!(key.to_ascii_lowercase().as_str(), "password" | "secret" | "token"))
                .map(|(key, value)| (key.clone(), scrub(value)))
                .collect::<Map<String, Value>>(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub).collect()),
        other => other.clone(),
    }
}

fn first_text(result: &Value) -> String {
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find_map(|item| item.get("text").and_then(Value::as_str)))
        .unwrap_or("");
    if text.chars().count() > TEXT_KEEP {
        format!("{}…", text.chars().take(TEXT_KEEP).collect::<String>())
    } else {
        text.to_string()
    }
}

fn expand_home(dir: &str) -> PathBuf {
    if let Some(rest) = dir.strip_prefix("~/").or_else(|| dir.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(dir)
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `20261217-093015`, UTC: the default recording folder's name.
pub fn stamp(secs: u64) -> String {
    let (y, m, d) = civil((secs / 86_400) as i64);
    let t = secs % 86_400;
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", t / 3600, t / 60 % 60, t % 60)
}

/// `2026-12-17T09:30:15Z`.
pub fn iso(secs: u64) -> String {
    let (y, m, d) = civil((secs / 86_400) as i64);
    let t = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", t / 3600, t / 60 % 60, t % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_format_in_utc() {
        assert_eq!(stamp(0), "19700101-000000");
        assert_eq!(iso(1_797_498_015), "2026-12-17T09:00:15Z");
        assert_eq!(stamp(1_797_498_015), "20261217-090015");
        assert_eq!(iso(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn secrets_never_reach_a_recording() {
        let args = json!({ "text": "hi", "password": "x", "fields": [{ "name": "a", "Password": "y" }], "token": "t", "secret": 1 });
        assert_eq!(scrub(&args), json!({ "text": "hi", "fields": [{ "name": "a" }] }));
    }

    #[test]
    fn replay_keeps_actions_that_worked_without_batches() {
        let steps = vec![
            json!({ "tool": "get_app_state", "args": { "app": "Calc" }, "isError": false }),
            json!({ "tool": "click", "args": { "element_id": "e3", "return_state": true, "state_query": "x" }, "isError": false }),
            json!({ "tool": "click", "args": { "element_id": "e9" }, "isError": true }),
            json!({ "tool": "run_steps", "args": { "steps": [
                { "tool": "type_text", "args": { "text": "1" } },
                { "tool": "screenshot", "args": {} },
                { "tool": "press_key", "args": { "key": "Return" } }
            ] }, "isError": false }),
            json!({ "tool": "browser_request_credentials", "args": { "tab_id": 1 }, "isError": false }),
            json!({ "tool": "run_script", "args": { "script": "1" }, "isError": false }),
        ];
        let replay = replay_steps(&steps);
        let tools: Vec<&str> = replay.iter().map(|s| s["tool"].as_str().unwrap()).collect();
        assert_eq!(tools, ["click"]);
        assert_eq!(replay[0]["args"], json!({ "element_id": "e3" }));
    }

    #[test]
    fn screenshots_follow_the_target() {
        assert_eq!(shot_target("browser_click", &json!({ "tab_id": 7 }), None), Some(ShotTarget::Tab(7)));
        assert_eq!(shot_target("click", &json!({ "element_id": "e1" }), Some("Calc")), Some(ShotTarget::App("Calc".into())));
        assert_eq!(shot_target("launch_app", &json!({ "app": "Paint" }), None), Some(ShotTarget::App("Paint".into())));
        assert_eq!(shot_target("click", &json!({}), None), None);
        assert_eq!(shot_target("quit_app", &json!({ "app": "Paint" }), None), None);
    }

    #[test]
    fn a_recording_writes_its_files() {
        let dir = std::env::temp_dir().join(format!("mcu-rec-test-{}", std::process::id()));
        let started = start(&json!({ "dir": dir.to_string_lossy(), "screenshots": true })).unwrap();
        assert!(started.contains("recording to"));
        assert!(start(&json!({})).unwrap_err().contains("already recording"));
        let ok = json!({ "isError": false, "content": [{ "type": "text", "text": "clicked" }] });
        assert_eq!(after_call("click", &json!({ "app": "Calc", "element_id": "e1" }), false), Some(ShotTarget::App("Calc".into())));
        record("click", &json!({ "app": "Calc", "element_id": "e1" }), &ok, 12, Some(Ok((vec![137, 80, 78, 71], "image/png".into()))));
        record("get_app_state", &json!({ "app": "Calc" }), &ok, 5, None);
        let summary = stop().unwrap();
        assert!(summary.contains("2 steps (1 action)"), "{summary}");
        assert!(summary.contains("1 screenshot"), "{summary}");
        let steps: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("steps.json")).unwrap()).unwrap();
        assert_eq!(steps["steps"][0]["screenshot"], json!("001-click.png"));
        assert!(dir.join("001-click.png").is_file());
        let replay: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("replay.json")).unwrap()).unwrap();
        assert_eq!(replay["steps"].as_array().unwrap().len(), 1);
        assert!(stop().unwrap_err().contains("not recording"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
