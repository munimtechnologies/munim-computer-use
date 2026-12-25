//! speak and listen: the system's text-to-speech voice and on-device speech
//! recognition, for talking with the person at the computer.
//!
//! Windows uses System.Speech (SAPI) through a short PowerShell child, which
//! every Windows install has; the text travels through an environment variable
//! so no quoting can turn it into a command. Linux speaks through
//! speech-dispatcher (`spd-say`) or eSpeak NG, whichever is installed, and has
//! no recogniser. A child left speaking (`wait: false`) is kept so Escape
//! pressed twice can silence it.

use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::voice_control;

/// The longest text speak accepts.
pub const MAX_TEXT: usize = 1000;
/// listen's default and largest listening time, in seconds.
pub const DEFAULT_LISTEN_SECS: f64 = 10.0;
pub const MAX_LISTEN_SECS: f64 = 60.0;

/// A speech still playing after a speak with wait=false.
static SPEAKING: Mutex<Option<Child>> = Mutex::new(None);

/// speak's checked arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeakRequest {
    pub text: String,
    pub voice: Option<String>,
    pub rate: f64,
    pub wait: bool,
}

impl SpeakRequest {
    pub fn parse(args: &Value) -> Result<Self, String> {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or("missing required argument 'text'")?;
        if text.chars().count() > MAX_TEXT {
            return Err(format!("text is longer than {MAX_TEXT} characters — split it"));
        }
        let rate = match args.get("rate").filter(|value| !value.is_null()) {
            None => 1.0,
            Some(value) => match value.as_f64() {
                Some(rate) if rate.is_finite() && (0.5..=2.0).contains(&rate) => rate,
                _ => return Err("rate must be a number from 0.5 to 2".into()),
            },
        };
        let voice = args
            .get("voice")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|voice| !voice.is_empty())
            .map(str::to_string);
        let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
        Ok(Self { text: text.to_string(), voice, rate, wait })
    }
}

/// SAPI's rate scale is -10..10, roughly doubling every 10 steps.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn sapi_rate(rate: f64) -> i32 {
    (10.0 * rate.log2()).round().clamp(-10.0, 10.0) as i32
}

/// spd-say's rate scale is -100..100 around the normal pace.
#[cfg_attr(windows, allow(dead_code))]
pub fn spd_rate(rate: f64) -> i32 {
    (100.0 * rate.log2()).round().clamp(-100.0, 100.0) as i32
}

/// eSpeak NG's words per minute, 175 being normal.
#[cfg_attr(windows, allow(dead_code))]
pub fn espeak_wpm(rate: f64) -> u32 {
    (175.0 * rate).round().clamp(80.0, 450.0) as u32
}

/// The first few words of what was said, for the reply.
pub fn quote(text: &str) -> String {
    let short: String = text.chars().take(60).collect();
    if text.chars().count() > 60 { format!("{short}…") } else { short }
}

/// Say `request.text` out loud. Voice control does not listen meanwhile.
pub fn speak(request: &SpeakRequest) -> Result<String, String> {
    stop_speaking();
    voice_control::mute(true);
    let said = say(request);
    if request.wait || said.is_err() {
        voice_control::mute(false);
    } else {
        std::thread::spawn(|| {
            while still_speaking() {
                std::thread::sleep(Duration::from_millis(50));
            }
            voice_control::mute(false);
        });
    }
    said
}

fn still_speaking() -> bool {
    let mut speaking = SPEAKING.lock().unwrap_or_else(|e| e.into_inner());
    speaking.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None)))
}

fn say(request: &SpeakRequest) -> Result<String, String> {
    let mut child = speech_command(request)?
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start text-to-speech: {error}"))?;
    let said = format!("said \"{}\"", quote(&request.text));
    if !request.wait {
        *SPEAKING.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
        return Ok(format!("{said} (still speaking)"));
    }
    // Long enough for 1000 characters at half speed, with room to spare.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(said),
            Ok(Some(_)) => {
                let mut detail = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    use std::io::Read;
                    let _ = stderr.read_to_string(&mut detail);
                }
                return Err(format!("text-to-speech failed: {}", last_line(&detail).unwrap_or("no reason given")));
            }
            Ok(None) if crate::user_stop::stopped() => {
                let _ = child.kill();
                return Err(crate::user_stop::stopped_text().to_string());
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                return Err("text-to-speech did not finish within 3 minutes".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(format!("text-to-speech failed: {error}")),
        }
    }
}

/// Silence a speech started with wait=false (Escape twice, or a new speak).
pub fn stop_speaking() {
    if let Some(mut child) = SPEAKING.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn last_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).filter(|line| !line.is_empty()).last()
}

#[cfg(windows)]
const SPEAK_PS: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer
$s.Rate = [int]$env:MCU_RATE
$want = $env:MCU_VOICE
if ($want) {
  $voices = $s.GetInstalledVoices() | Where-Object { $_.Enabled } | ForEach-Object { $_.VoiceInfo }
  $pick = $voices | Where-Object { $_.Name -like "*$want*" } | Select-Object -First 1
  if (-not $pick) { $pick = $voices | Where-Object { $_.Culture.Name -eq $want -or $_.Culture.Name -like "$want*" } | Select-Object -First 1 }
  if (-not $pick) { [Console]::Error.WriteLine("no installed voice matches '$want'; installed: " + (($voices | ForEach-Object { $_.Name + ' (' + $_.Culture.Name + ')' }) -join ', ')); exit 3 }
  $s.SelectVoice($pick.Name)
}
$s.Speak($env:MCU_TEXT)
"#;

#[cfg(windows)]
fn speech_command(request: &SpeakRequest) -> Result<Command, String> {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", SPEAK_PS])
        .env("MCU_TEXT", &request.text)
        .env("MCU_RATE", sapi_rate(request.rate).to_string())
        .env("MCU_VOICE", request.voice.clone().unwrap_or_default())
        // CREATE_NO_WINDOW: no console flashes up while it talks.
        .creation_flags(0x0800_0000);
    Ok(command)
}

#[cfg(not(windows))]
fn speech_command(request: &SpeakRequest) -> Result<Command, String> {
    if let Some(spd) = find_program("spd-say") {
        let mut command = Command::new(spd);
        command.arg("-w").arg("-r").arg(spd_rate(request.rate).to_string());
        if let Some(voice) = &request.voice {
            command.arg("-l").arg(voice);
        }
        command.arg("--").arg(&request.text);
        return Ok(command);
    }
    for name in ["espeak-ng", "espeak"] {
        if let Some(espeak) = find_program(name) {
            let mut command = Command::new(espeak);
            command.arg("-s").arg(espeak_wpm(request.rate).to_string());
            if let Some(voice) = &request.voice {
                command.arg("-v").arg(voice);
            }
            command.arg("--").arg(&request.text);
            return Ok(command);
        }
    }
    Err("no text-to-speech program found — install speech-dispatcher (spd-say) or espeak-ng".into())
}

#[cfg(not(windows))]
fn find_program(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|candidate| candidate.is_file())
}

/// listen's checked arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct ListenRequest {
    pub seconds: f64,
    pub language: Option<String>,
}

impl ListenRequest {
    pub fn parse(args: &Value) -> Result<Self, String> {
        let seconds = match args.get("timeout_seconds").filter(|value| !value.is_null()) {
            None => DEFAULT_LISTEN_SECS,
            Some(value) => match value.as_f64() {
                Some(seconds) if seconds.is_finite() && (1.0..=MAX_LISTEN_SECS).contains(&seconds) => seconds,
                _ => return Err(format!("timeout_seconds must be a number from 1 to {MAX_LISTEN_SECS:.0}")),
            },
        };
        Ok(Self { seconds, language: language_arg(args)? })
    }
}

/// `language` of listen and voice_control, when given.
pub fn language_arg(args: &Value) -> Result<Option<String>, String> {
    let language = args.get("language").and_then(Value::as_str).map(str::trim).filter(|language| !language.is_empty());
    if language.is_some_and(|language| !language.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
        return Err("language must be a code such as en-US".into());
    }
    Ok(language.map(|language| language.replace('_', "-")))
}

/// What listen heard, worded for the reply.
pub fn heard_text(heard: Option<&str>, seconds: f64) -> String {
    match heard.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => format!("heard: \"{text}\""),
        None => format!("heard nothing within {} s", trim_float(seconds)),
    }
}

fn trim_float(value: f64) -> String {
    let text = format!("{value:.1}");
    text.strip_suffix(".0").map(str::to_string).unwrap_or(text)
}

#[cfg(windows)]
const LISTEN_PS: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
Add-Type -AssemblyName System.Speech
$installed = [System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers()
if ($installed.Count -eq 0) { [Console]::Error.WriteLine('no speech recognizer is installed (Settings > Time & language > Speech adds one)'); exit 3 }
$info = $null
if ($env:MCU_LANG) { $info = $installed | Where-Object { $_.Culture.Name -eq $env:MCU_LANG -or $_.Culture.Name -like ($env:MCU_LANG + '*') } | Select-Object -First 1 }
if (-not $info) {
  if ($env:MCU_LANG) { [Console]::Error.WriteLine('no speech recognizer for ' + $env:MCU_LANG + '; installed: ' + (($installed | ForEach-Object { $_.Culture.Name }) -join ', ')); exit 3 }
  $info = $installed | Where-Object { $_.Culture.Name -eq [Globalization.CultureInfo]::CurrentUICulture.Name } | Select-Object -First 1
  if (-not $info) { $info = $installed[0] }
}
$r = New-Object System.Speech.Recognition.SpeechRecognitionEngine($info)
$r.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar))
try { $r.SetInputToDefaultAudioDevice() } catch { [Console]::Error.WriteLine('no microphone is available: ' + $_.Exception.Message); exit 4 }
$t = [TimeSpan]::FromSeconds([double]$env:MCU_SECS)
$r.InitialSilenceTimeout = $t
$r.BabbleTimeout = $t
$r.EndSilenceTimeout = [TimeSpan]::FromSeconds(1.5)
$result = $r.Recognize($t)
if ($result) { [Console]::Out.Write('HEARD:' + $result.Text) } else { [Console]::Out.Write('HEARD:') }
"#;

/// Listen once and return the words, or None when nothing was said.
#[cfg(windows)]
pub fn listen(request: &ListenRequest) -> Result<Option<String>, String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", LISTEN_PS])
        .env("MCU_SECS", request.seconds.to_string())
        .env("MCU_LANG", request.language.clone().unwrap_or_default())
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start speech recognition: {error}"))?;
    // PowerShell and the recogniser take a few seconds to load.
    let deadline = Instant::now() + Duration::from_secs_f64(request.seconds + 20.0);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if crate::user_stop::stopped() => {
                let _ = child.kill();
                return Ok(None);
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                return Err("speech recognition did not answer in time".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(format!("speech recognition failed: {error}")),
        }
    };
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut err);
    }
    if !status.success() {
        return Err(format!("speech recognition failed: {}", last_line(&err).unwrap_or("no reason given")));
    }
    Ok(parse_heard(&out))
}

#[cfg(not(windows))]
pub fn listen(_request: &ListenRequest) -> Result<Option<String>, String> {
    Err("listen is not available on Linux (no on-device speech recognizer); ask in text instead".into())
}

/// The recogniser child's answer: `HEARD:<words>`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_heard(output: &str) -> Option<String> {
    let at = output.rfind("HEARD:")?;
    let text = output[at + "HEARD:".len()..].trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn speak_arguments_are_checked() {
        let request = SpeakRequest::parse(&json!({ "text": "  hello  " })).unwrap();
        assert_eq!(request, SpeakRequest { text: "hello".into(), voice: None, rate: 1.0, wait: true });
        assert!(SpeakRequest::parse(&json!({})).unwrap_err().contains("text"));
        assert!(SpeakRequest::parse(&json!({ "text": "x".repeat(1001) })).unwrap_err().contains("1000"));
        assert!(SpeakRequest::parse(&json!({ "text": "a", "rate": 3 })).unwrap_err().contains("0.5 to 2"));
        let full = SpeakRequest::parse(&json!({ "text": "a", "rate": 2, "voice": "en-GB", "wait": false })).unwrap();
        assert_eq!((full.rate, full.voice.as_deref(), full.wait), (2.0, Some("en-GB"), false));
    }

    #[test]
    fn rates_map_to_each_engine() {
        assert_eq!(sapi_rate(1.0), 0);
        assert_eq!(sapi_rate(2.0), 10);
        assert_eq!(sapi_rate(0.5), -10);
        assert_eq!(spd_rate(1.0), 0);
        assert_eq!(spd_rate(2.0), 100);
        assert_eq!(espeak_wpm(1.0), 175);
        assert_eq!(espeak_wpm(2.0), 350);
    }

    #[test]
    fn listen_arguments_and_replies() {
        assert_eq!(ListenRequest::parse(&json!({})).unwrap().seconds, 10.0);
        assert!(ListenRequest::parse(&json!({ "timeout_seconds": 0.5 })).is_err());
        assert!(ListenRequest::parse(&json!({ "timeout_seconds": 61 })).is_err());
        assert!(ListenRequest::parse(&json!({ "language": "en-US; rm" })).is_err());
        assert_eq!(ListenRequest::parse(&json!({ "language": "fr-FR" })).unwrap().language.as_deref(), Some("fr-FR"));
        assert_eq!(parse_heard("noise\nHEARD:open the file"), Some("open the file".into()));
        assert_eq!(parse_heard("HEARD:"), None);
        assert_eq!(parse_heard(""), None);
        assert_eq!(heard_text(Some("yes"), 3.0), "heard: \"yes\"");
        assert_eq!(heard_text(None, 3.0), "heard nothing within 3 s");
        assert_eq!(heard_text(Some("  "), 2.5), "heard nothing within 2.5 s");
    }

    #[test]
    fn quotes_are_short() {
        assert_eq!(quote("hi"), "hi");
        assert!(quote(&"a".repeat(80)).ends_with('…'));
    }
}
