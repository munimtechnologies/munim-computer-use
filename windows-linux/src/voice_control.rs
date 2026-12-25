//! voice_control: the person drives the session by speaking.
//!
//! `listen` on its own opens the microphone for one answer. Here it stays open
//! between calls, so nothing said while the agent works is lost: `listen` hands
//! over what was said, and anything said during another tool is added to that
//! tool's result. "Stop" on its own refuses every action at once, until the
//! agent listens again; "stop listening" closes the microphone, whatever the
//! agent does. Nothing is heard while `speak` is talking, so the agent does not
//! take its own voice for the person's.
//!
//! The recogniser runs in a child process (see `voice.rs` for why PowerShell),
//! which ends with this server because its input closes.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::user_stop;

/// The microphone closes after this long without a tool call.
#[cfg_attr(not(windows), allow(dead_code))]
const IDLE_OFF: Duration = Duration::from_secs(300);
/// Below this the recogniser was guessing (SAPI's own "low" band ends near it).
const UNSURE: f64 = 0.5;
/// What waits for the agent at most; the oldest goes first.
const MAX_WAITING: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Heard {
    pub text: String,
    pub unsure: bool,
}

/// What one utterance means to the server itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Meaning {
    /// Words for the agent.
    Words,
    /// Stop acting now.
    Stop,
    /// Close the microphone.
    Off,
    /// Not meant for the agent: it lacks the wake word.
    Ignored,
}

/// Whole utterances that stop the agent, as `plain` writes them, by language.
const STOP: [(&str, &[&str]); 6] = [
    ("en", &["stop", "stop it", "stop that", "stop now", "cancel", "cancel that"]),
    ("de", &["stopp", "halt", "anhalten", "abbrechen"]),
    ("es", &["para", "detente", "alto", "cancela"]),
    ("fr", &["arrête", "arrêtez", "annule"]),
    ("ja", &["止めて", "ストップ"]),
    ("zh", &["停止", "停", "取消"]),
];
/// The same for closing the microphone.
const OFF: [(&str, &[&str]); 4] = [
    ("en", &["stop listening", "stop voice control", "turn off voice control", "voice control off", "end voice control"]),
    ("de", &["nicht mehr zuhören"]),
    ("es", &["deja de escuchar"]),
    ("fr", &["arrête d'écouter"]),
];
/// Words people put around "stop", and "to", which recognizers hear before it.
const AROUND: [&str; 13] = ["to", "uh", "um", "oh", "ok", "okay", "no", "please", "hey", "now", "just", "wait", "and"];

/// Whether `said` is one of `phrases` in any language, give or take `AROUND`.
fn is_one_of(said: &str, phrases: &[(&str, &[&str])]) -> bool {
    let known = |said: &str| phrases.iter().any(|(_, phrases)| phrases.contains(&said));
    let around = |word: &&str| AROUND.contains(word);
    let words: Vec<&str> = said.split(' ').skip_while(around).collect();
    let end = words.iter().rposition(|word| !around(word)).map_or(0, |last| last + 1);
    known(said) || known(&words[..end].join(" "))
}

/// The phrases the recogniser should listen for by name: heard as plain
/// dictation, a short "stop" is often taken for something else.
#[cfg_attr(not(windows), allow(dead_code))]
fn commands() -> String {
    let lines = STOP.iter().chain(&OFF).map(|(language, phrases)| format!("{language}:{}", phrases.join("|")));
    lines.collect::<Vec<_>>().join("\n")
}

/// Lower case, without punctuation around words or doubled spaces.
fn plain(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What `text` means, and the words to hand over: without the wake word when
/// one is set. Stopping never needs it.
pub fn understand(text: &str, wake: Option<&str>) -> (Meaning, String) {
    let said = plain(text);
    let wake = wake.map(plain).filter(|wake| !wake.is_empty());
    let after_wake = wake.as_ref().and_then(|wake| {
        let rest = said.strip_prefix(wake.as_str())?;
        (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim_start())
    });
    let command = after_wake.unwrap_or(&said);
    if is_one_of(command, &OFF) {
        return (Meaning::Off, text.trim().to_string());
    }
    if is_one_of(command, &STOP) {
        return (Meaning::Stop, text.trim().to_string());
    }
    match (&wake, after_wake) {
        (None, _) => (Meaning::Words, text.trim().to_string()),
        (Some(_), None | Some("")) => (Meaning::Ignored, String::new()),
        // As it was said, minus as many words as the wake word has.
        (Some(wake), Some(_)) => {
            let words = wake.split(' ').count();
            (Meaning::Words, text.split_whitespace().skip(words).collect::<Vec<_>>().join(" "))
        }
    }
}

#[derive(Default)]
struct Inbox {
    /// Which session is on; a reader left from an earlier one is ignored.
    session: u64,
    on: bool,
    wake: Option<String>,
    waiting: VecDeque<Heard>,
    /// `listen` is waiting right now, so "stop" is an answer, not a stop.
    listening: bool,
    /// Why the microphone closed by itself, until the agent is told.
    closed: Option<String>,
}

impl Inbox {
    /// Takes in one utterance; the caller acts on what it means.
    fn hear(&mut self, text: &str, confidence: f64) -> Meaning {
        let (meaning, words) = understand(text, self.wake.as_deref());
        if meaning != Meaning::Ignored {
            if self.waiting.len() == MAX_WAITING {
                self.waiting.pop_front();
            }
            self.waiting.push_back(Heard { text: words, unsure: confidence < UNSURE });
        }
        if meaning == Meaning::Stop && self.listening { Meaning::Words } else { meaning }
    }
}

static INBOX: Mutex<Inbox> =
    Mutex::new(Inbox { session: 0, on: false, wake: None, waiting: VecDeque::new(), listening: false, closed: None });
static ARRIVED: Condvar = Condvar::new();

fn inbox() -> MutexGuard<'static, Inbox> {
    INBOX.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub fn is_on() -> bool {
    inbox().on
}

/// One utterance, for a reply.
fn quoted(heard: &Heard) -> String {
    let unsure = if heard.unsure { " (not sure of these words — ask before acting on them)" } else { "" };
    format!("\"{}\"{unsure}", heard.text)
}

fn all_quoted(heard: &[Heard]) -> String {
    heard.iter().map(quoted).collect::<Vec<_>>().join(", then ")
}

/// `listen` while voice control is on: what was said since the agent last
/// heard, or the next thing said. None when voice control is off.
pub fn listen(seconds: f64) -> Option<Result<String, String>> {
    let mut inbox = inbox();
    if !inbox.on && inbox.waiting.is_empty() && inbox.closed.is_none() {
        return None;
    }
    // Listening is what a spoken stop asks for.
    user_stop::voice_stop(false);
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    inbox.listening = true;
    while inbox.on && inbox.waiting.is_empty() && !user_stop::stopped() && Instant::now() < deadline {
        inbox = ARRIVED.wait_timeout(inbox, Duration::from_millis(50)).unwrap_or_else(|poison| poison.into_inner()).0;
    }
    inbox.listening = false;
    let heard: Vec<Heard> = inbox.waiting.drain(..).collect();
    let closed = inbox.closed.take().map(|why| format!("voice control is off: {why}"));
    Some(Ok(match (heard.is_empty(), closed) {
        (false, None) => format!("heard: {}", all_quoted(&heard)),
        (false, Some(closed)) => format!("heard: {}\n{closed}", all_quoted(&heard)),
        (true, Some(closed)) => closed,
        (true, None) if user_stop::stopped() => return Some(Err(user_stop::stopped_text().to_string())),
        (true, None) => format!(
            "{}; voice control is still on — call listen again to keep waiting",
            crate::voice::heard_text(None, seconds)
        ),
    }))
}

/// What was said while another tool ran, to add to its result.
pub fn said_meanwhile(tool: &str) -> Option<String> {
    if matches!(tool, "listen" | "voice_control") {
        return None;
    }
    let mut inbox = inbox();
    let heard: Vec<Heard> = inbox.waiting.drain(..).collect();
    let mut lines = Vec::new();
    if !heard.is_empty() {
        lines.push(format!("the person said while you were working: {}", all_quoted(&heard)));
    }
    if let Some(why) = inbox.closed.take() {
        lines.push(format!("voice control is off: {why}"));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Acts on an utterance from session `session`.
#[cfg_attr(not(windows), allow(dead_code))]
fn arrived(session: u64, text: &str, confidence: f64) {
    let meaning = {
        let mut inbox = inbox();
        if inbox.session != session || !inbox.on {
            return;
        }
        inbox.hear(text, confidence)
    };
    match meaning {
        Meaning::Stop => {
            user_stop::voice_stop(true);
            eprintln!("munim-computer-use: the user said stop; actions are refused until the agent listens");
            #[cfg(any(windows, target_os = "linux"))]
            crate::platform::agent_cursor::AgentCursor::shared().hide();
        }
        Meaning::Off => close(session, Some("the person turned it off by voice".into())),
        Meaning::Words | Meaning::Ignored => {}
    }
    ARRIVED.notify_all();
}

/// Closes the microphone if `session` is still the one that is on. `why` is
/// told to the agent; None when the agent asked for it.
fn close(session: u64, why: Option<String>) {
    {
        let mut inbox = inbox();
        if inbox.session != session || !inbox.on {
            return;
        }
        inbox.on = false;
        inbox.closed = why;
    }
    user_stop::voice_stop(false);
    #[cfg(windows)]
    recogniser::end();
    ARRIVED.notify_all();
}

/// Stop hearing while `speak` talks, and hear again after.
pub fn mute(muted: bool) {
    #[cfg(windows)]
    if is_on() {
        recogniser::tell(if muted { "mute" } else { "hear" });
    }
    #[cfg(not(windows))]
    let _ = muted;
}

/// voice_control's checked arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub start: bool,
    pub language: Option<String>,
    pub wake: Option<String>,
}

impl Request {
    pub fn parse(args: &Value) -> Result<Self, String> {
        let start = match args.get("action").and_then(Value::as_str) {
            Some("start") => true,
            Some("stop") => false,
            _ => return Err("action must be start or stop".into()),
        };
        let wake = args.get("wake_word").and_then(Value::as_str).map(str::trim).filter(|word| !word.is_empty());
        if wake.is_some_and(|word| word.chars().count() > 40 || plain(word).is_empty()) {
            return Err("wake_word must be a word or a short phrase".into());
        }
        Ok(Self { start, language: crate::voice::language_arg(args)?, wake: wake.map(str::to_string) })
    }
}

pub fn run(request: &Request) -> Result<String, String> {
    let session = inbox().session;
    let was_on = is_on();
    close(session, None);
    if !request.start {
        let mut inbox = inbox();
        inbox.waiting.clear();
        inbox.closed = None;
        return Ok(if was_on { "voice control is off, and the microphone is closed" } else { "voice control was not on" }.into());
    }
    start(request)
}

#[cfg(not(windows))]
fn start(_request: &Request) -> Result<String, String> {
    Err("voice_control is not available on Linux (no on-device speech recognizer); take instructions in text instead".into())
}

#[cfg(windows)]
fn start(request: &Request) -> Result<String, String> {
    // One that is still talking would be the first thing heard.
    crate::voice::stop_speaking();
    let session = {
        let mut inbox = inbox();
        let session = inbox.session + 1;
        *inbox = Inbox { session, on: true, wake: request.wake.clone(), ..Inbox::default() };
        session
    };
    let language = recogniser::start(session, request.language.as_deref()).inspect_err(|_| {
        close(session, None);
        inbox().closed = None;
    })?;
    std::thread::spawn(move || {
        while is_on() && inbox().session == session {
            if user_stop::quiet_for(IDLE_OFF) {
                close(session, Some("no tool was called for 5 minutes".into()));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    Ok(started_text(&language, request.wake.as_deref()))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn started_text(language: &str, wake: Option<&str>) -> String {
    let wake = wake.map(|word| format!(" Only what starts with \"{word}\" is passed on.")).unwrap_or_default();
    format!(
        "voice control is on ({language}): the microphone stays open.{wake} Now take instructions by voice: say you are ready \
         with speak, call listen, do what was asked, say the result in a few words with speak, and call listen again; keep going \
         until the person ends it. What they say while you work is added to that tool's result. \"Stop\" refuses your actions until \
         you listen again, and \"stop listening\" ends voice control. A microphone also picks up videos and other people, so ask \
         before anything that cannot be undone. Call voice_control with action stop when you are done."
    )
}

#[cfg(windows)]
mod recogniser {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::Mutex;
    use std::sync::mpsc;
    use std::time::Duration;

    static RUNNING: Mutex<Option<(Child, ChildStdin)>> = Mutex::new(None);

    /// Prints `READY:<language>`, then `HEARD:<confidence>|<words>` for each
    /// utterance and `END:<why>` when the audio ends. Reads `mute` and `hear`;
    /// the end of its input ends it.
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -ReferencedAssemblies System.Speech -TypeDefinition @'
using System;
using System.IO;
using System.Linq;
using System.Text;
using System.Threading;
using System.Globalization;
using System.Speech.Recognition;
public static class Mcu {
  static readonly StreamWriter Out = new StreamWriter(Console.OpenStandardOutput(), new UTF8Encoding(false)) { AutoFlush = true };
  static readonly ManualResetEvent Idle = new ManualResetEvent(true);
  static volatile bool muted;
  static void Say(string line) { lock (Out) { Out.WriteLine(line.Replace("\r", " ").Replace("\n", " ")); } }
  public static int Run(string language, string file, string commands) {
    var all = SpeechRecognitionEngine.InstalledRecognizers();
    if (all.Count == 0) { Say("END:no speech recognizer is installed (Settings > Time & language > Speech adds one)"); return 3; }
    RecognizerInfo info = null;
    if (language != "") {
      info = all.FirstOrDefault(r => r.Culture.Name.StartsWith(language, StringComparison.OrdinalIgnoreCase));
      if (info == null) { Say("END:no speech recognizer for " + language + "; installed: " + string.Join(", ", all.Select(r => r.Culture.Name))); return 3; }
    }
    if (info == null) info = all.FirstOrDefault(r => r.Culture.Name == CultureInfo.CurrentUICulture.Name) ?? all[0];
    var engine = new SpeechRecognitionEngine(info);
    engine.LoadGrammar(new DictationGrammar());
    var phrases = commands.Split('\n').Select(l => l.Split(new[] { ':' }, 2))
      .Where(l => l.Length == 2 && l[0] == info.Culture.TwoLetterISOLanguageName).SelectMany(l => l[1].Split('|')).ToArray();
    if (phrases.Length > 0) {
      try {
        engine.LoadGrammar(new Grammar(new GrammarBuilder(new Choices(phrases)) { Culture = info.Culture }) { Priority = 127 });
      } catch (Exception) { /* dictation still hears them, less surely */ }
    }
    engine.InitialSilenceTimeout = TimeSpan.Zero;
    engine.BabbleTimeout = TimeSpan.Zero;
    engine.EndSilenceTimeout = TimeSpan.FromSeconds(0.8);
    engine.EndSilenceTimeoutAmbiguous = TimeSpan.FromSeconds(1);
    try {
      if (file != "") engine.SetInputToWaveFile(file); else engine.SetInputToDefaultAudioDevice();
    } catch (Exception e) { Say("END:no microphone is available: " + e.Message); return 4; }
    engine.SpeechRecognized += (s, e) => {
      if (!muted) Say("HEARD:" + e.Result.Confidence.ToString("0.00", CultureInfo.InvariantCulture) + "|" + e.Result.Text);
    };
    engine.RecognizeCompleted += (s, e) => {
      Idle.Set();
      if (e.Error != null) Say("END:the microphone stopped: " + e.Error.Message);
      else if (e.InputStreamEnded && file == "") Say("END:the microphone was disconnected");
    };
    Idle.Reset();
    engine.RecognizeAsync(RecognizeMode.Multiple);
    Say("READY:" + info.Culture.Name);
    string line;
    while ((line = Console.In.ReadLine()) != null) {
      if (line == "mute" && !muted) { muted = true; engine.RecognizeAsyncCancel(); }
      else if (line == "hear" && muted) {
        Idle.WaitOne(3000);
        muted = false;
        Idle.Reset();
        try { engine.RecognizeAsync(RecognizeMode.Multiple); } catch (Exception e) { Say("END:the microphone stopped: " + e.Message); }
      }
    }
    return 0;
  }
}
'@
exit [Mcu]::Run([string]$env:MCU_LANG, [string]$env:MCU_FILE, [string]$env:MCU_COMMANDS)
"#;

    /// Starts the child for `session` and waits until it hears. Returns the
    /// language it recognises.
    pub fn start(session: u64, language: Option<&str>) -> Result<String, String> {
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", SCRIPT])
            .env("MCU_LANG", language.unwrap_or_default())
            // A recording in place of the microphone, for tests.
            .env("MCU_FILE", crate::identity::env_var("VOICE_FILE").unwrap_or_default())
            .env("MCU_COMMANDS", super::commands())
            // CREATE_NO_WINDOW
            .creation_flags(0x0800_0000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("could not start speech recognition: {error}"))?;
        let (Some(input), Some(output), Some(mut errors)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err("could not start speech recognition".into());
        };
        *RUNNING.lock().unwrap_or_else(|poison| poison.into_inner()) = Some((child, input));
        let (ready, told) = mpsc::channel();
        std::thread::spawn(move || {
            let mut started = false;
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Some(language) = line.strip_prefix("READY:") {
                    started = true;
                    let _ = ready.send(Ok(language.to_string()));
                } else if let Some((confidence, words)) = line.strip_prefix("HEARD:").and_then(|rest| rest.split_once('|')) {
                    super::arrived(session, words, confidence.parse().unwrap_or(0.0));
                } else if let Some(why) = line.strip_prefix("END:") {
                    if !started {
                        let _ = ready.send(Err(why.to_string()));
                        return;
                    }
                    super::close(session, Some(why.to_string()));
                    return;
                }
            }
            if started {
                super::close(session, Some("the speech recognizer stopped".into()));
            } else {
                let mut detail = String::new();
                let _ = errors.read_to_string(&mut detail);
                let why = detail.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("no reason given").to_string();
                let _ = ready.send(Err(format!("speech recognition failed: {why}")));
            }
        });
        // PowerShell and the recogniser take a few seconds to load.
        told.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| Err("speech recognition did not start in time".into()))
    }

    pub fn tell(word: &str) {
        if let Some((_, input)) = RUNNING.lock().unwrap_or_else(|poison| poison.into_inner()).as_mut() {
            let _ = writeln!(input, "{word}").and_then(|()| input.flush());
        }
    }

    pub fn end() {
        if let Some((mut child, _)) = RUNNING.lock().unwrap_or_else(|poison| poison.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_whole_utterance_stops() {
        for said in ["Stop", "stop.", " STOP it! ", "Cancel that", "Halt", "arrête", "to stop", "okay, stop please", "No, stop now!", "wait stop"] {
            assert_eq!(understand(said, None).0, Meaning::Stop, "{said}");
        }
        for said in ["stop the music", "click the stop button", "cancel my meeting", "open the calculator", "no", "to", "okay go", "do not stop"] {
            assert_eq!(understand(said, None), (Meaning::Words, said.to_string()));
        }
        for said in ["Stop listening.", "to stop listening", "turn off voice control"] {
            assert_eq!(understand(said, None).0, Meaning::Off, "{said}");
        }
    }

    #[test]
    fn the_recogniser_gets_every_stop_phrase_of_its_language() {
        let commands = commands();
        let english: Vec<&str> = commands.lines().filter_map(|line| line.strip_prefix("en:")).flat_map(|line| line.split('|')).collect();
        for said in ["stop", "cancel that", "stop listening"] {
            assert!(english.contains(&said), "{commands}");
        }
        assert!(!english.contains(&"halt"));
    }

    #[test]
    fn a_wake_word_filters_everything_but_stopping() {
        let wake = Some("Hey Munim");
        assert_eq!(understand("Hey Munim, open Safari", wake), (Meaning::Words, "open Safari".into()));
        assert_eq!(understand("open Safari", wake).0, Meaning::Ignored);
        assert_eq!(understand("hey munimum open it", wake).0, Meaning::Ignored);
        assert_eq!(understand("Hey Munim", wake).0, Meaning::Ignored);
        assert_eq!(understand("stop", wake).0, Meaning::Stop);
        assert_eq!(understand("Hey Munim, stop listening", wake).0, Meaning::Off);
    }

    #[test]
    fn what_is_said_waits_for_the_agent_in_order() {
        let mut inbox = Inbox { on: true, ..Inbox::default() };
        assert_eq!(inbox.hear("open Notes", 0.9), Meaning::Words);
        assert_eq!(inbox.hear("mumble", 0.2), Meaning::Words);
        assert_eq!(inbox.hear("stop", 0.9), Meaning::Stop);
        let heard: Vec<Heard> = inbox.waiting.iter().cloned().collect();
        assert_eq!(all_quoted(&heard[..2]), "\"open Notes\", then \"mumble\" (not sure of these words — ask before acting on them)");
        // Said in answer to listen, stop is only a word.
        inbox.listening = true;
        assert_eq!(inbox.hear("stop", 0.9), Meaning::Words);
        for index in 0..30 {
            inbox.hear(&format!("word {index}"), 1.0);
        }
        assert_eq!(inbox.waiting.len(), MAX_WAITING);
        assert_eq!(inbox.waiting.back().unwrap().text, "word 29");
    }

    #[test]
    fn arguments_are_checked() {
        assert_eq!(Request::parse(&json!({ "action": "start" })).unwrap(), Request { start: true, language: None, wake: None });
        let full = Request::parse(&json!({ "action": "start", "language": "de-DE", "wake_word": " Computer " })).unwrap();
        assert_eq!((full.language.as_deref(), full.wake.as_deref()), (Some("de-DE"), Some("Computer")));
        assert!(Request::parse(&json!({})).unwrap_err().contains("start or stop"));
        assert!(Request::parse(&json!({ "action": "start", "language": "en; rm" })).is_err());
        assert!(Request::parse(&json!({ "action": "start", "wake_word": "..." })).is_err());
        assert!(started_text("en-US", Some("computer")).contains("starts with \"computer\""));
    }
}
