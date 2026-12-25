//! Escape twice stops the agent.
//!
//! The person at the computer can take over at any moment by pressing Escape
//! twice in quick succession while the agent is working. From then on every
//! tool that acts is refused with a message telling the agent to stop and ask
//! them, until the agent has gone quiet (no call for 15 s), which is what
//! happens once it has stopped and handed the turn back. Tools that only look
//! (screenshots, reads) keep working, so the agent can still describe where it
//! left off.
//!
//! The key is read from the physical keyboard state on a background poller
//! (`GetAsyncKeyState` on Windows, the X11 keymap on Linux), so it needs no
//! focus and holds nothing back from the app the person is typing into. An
//! Escape the agent itself just sent is ignored. `COMPUTER_USE_ESCAPE_STOP=0`
//! turns it off.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The refusal every acting tool returns while stopped; callers put `error: `
/// before it.
const ESCAPE_TEXT: &str = "stopped_by_user: the person at the computer pressed Escape twice to take over. \
     Stop now, do not retry this or any other action, and ask them what to do next.";

/// The same after the person said "stop" to voice control, which lasts until
/// the agent listens to them.
const VOICE_TEXT: &str = "stopped_by_user: the person at the computer said \"stop\". \
     Stop now, do not retry this or any other action, and call listen to hear what they want next.";

/// A press only counts while the agent is at work: a call is running, or one
/// started or ended this recently.
const ARMED_FOR: Duration = Duration::from_secs(20);
/// The second press must follow the first this quickly.
const DOUBLE_PRESS: Duration = Duration::from_millis(700);
/// Presses this soon after the agent sent Escape itself are its own.
const AGENT_ECHO: Duration = Duration::from_millis(400);
/// The stop lifts once no call has arrived for this long.
const QUIET_CLEARS: Duration = Duration::from_secs(15);
/// How often the poller reads the key.
const POLL: Duration = Duration::from_millis(25);

#[derive(Default)]
pub struct StopState {
    calls_running: usize,
    last_call: Option<Instant>,
    last_press: Option<Instant>,
    last_agent_escape: Option<Instant>,
    stopped: bool,
    /// Stopped by voice; quiet does not lift this, listening does.
    by_voice: bool,
}

impl StopState {
    /// A tools/call starts: a stale stop lifts first (the agent went quiet),
    /// then the call counts as activity.
    pub fn begin_call(&mut self, now: Instant) {
        self.clear_if_quiet(now);
        self.calls_running += 1;
        self.last_call = Some(now);
    }

    pub fn end_call(&mut self, now: Instant) {
        self.calls_running = self.calls_running.saturating_sub(1);
        self.last_call = Some(now);
    }

    fn clear_if_quiet(&mut self, now: Instant) {
        if self.stopped
            && self.calls_running == 0
            && self.last_call.is_none_or(|last| now.duration_since(last) >= QUIET_CLEARS)
        {
            self.stopped = false;
            self.last_press = None;
        }
    }

    pub fn agent_sent_escape(&mut self, now: Instant) {
        self.last_agent_escape = Some(now);
    }

    fn armed(&self, now: Instant) -> bool {
        self.calls_running > 0 || self.last_call.is_some_and(|last| now.duration_since(last) <= ARMED_FOR)
    }

    /// Escape went down. True when this press stopped the agent.
    pub fn press(&mut self, now: Instant) -> bool {
        if self.stopped {
            return false;
        }
        if self.last_agent_escape.is_some_and(|sent| now.duration_since(sent) <= AGENT_ECHO) || !self.armed(now) {
            self.last_press = None;
            return false;
        }
        match self.last_press {
            Some(first) if now.duration_since(first) <= DOUBLE_PRESS => {
                self.stopped = true;
                self.last_press = None;
                true
            }
            _ => {
                self.last_press = Some(now);
                false
            }
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped || self.by_voice
    }

    /// No call running, and none for `time`.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn quiet_for(&self, time: Duration, now: Instant) -> bool {
        self.calls_running == 0 && self.last_call.is_some_and(|last| now.duration_since(last) >= time)
    }
}

static STATE: Mutex<StopState> = Mutex::new(StopState {
    calls_running: 0,
    last_call: None,
    last_press: None,
    last_agent_escape: None,
    stopped: false,
    by_voice: false,
});

fn with_state<T>(work: impl FnOnce(&mut StopState) -> T) -> T {
    work(&mut STATE.lock().unwrap_or_else(|poison| poison.into_inner()))
}

pub fn begin_call() {
    with_state(|state| state.begin_call(Instant::now()));
}

pub fn end_call() {
    with_state(|state| state.end_call(Instant::now()));
}

pub fn stopped() -> bool {
    with_state(|state| state.is_stopped())
}

/// What a refused tool says: who stopped it, and what to do now.
pub fn stopped_text() -> &'static str {
    with_state(|state| if state.stopped || !state.by_voice { ESCAPE_TEXT } else { VOICE_TEXT })
}

/// The person said "stop" (true), or the agent is listening again (false).
pub fn voice_stop(stop: bool) {
    with_state(|state| state.by_voice = stop);
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn quiet_for(time: Duration) -> bool {
    with_state(|state| state.quiet_for(time, Instant::now()))
}

/// Call before and after the agent sends Escape through the OS.
pub fn agent_sent_escape() {
    with_state(|state| state.agent_sent_escape(Instant::now()));
}

/// Whether a key name means Escape.
pub fn is_escape(key: &str) -> bool {
    let key = key.trim();
    key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc")
}

fn enabled() -> bool {
    match crate::identity::env_var("ESCAPE_STOP") {
        Some(value) => {
            let value = value.trim();
            !(value == "0" || value.eq_ignore_ascii_case("false") || value.eq_ignore_ascii_case("off"))
        }
        None => true,
    }
}

/// Start the background poller, once, for the server process.
pub fn start() {
    if !enabled() {
        return;
    }
    let Some(mut key) = keyboard::EscapeKey::open() else {
        return;
    };
    let _ = std::thread::Builder::new().name("munim-escape-stop".into()).spawn(move || {
        let mut was_down = false;
        loop {
            std::thread::sleep(POLL);
            let Some(down) = key.is_down() else {
                return;
            };
            if down && !was_down && with_state(|state| state.press(Instant::now())) {
                eprintln!(
                    "munim-computer-use: the user pressed Escape twice; actions are refused until the agent goes quiet"
                );
                #[cfg(any(windows, target_os = "linux"))]
                crate::platform::agent_cursor::AgentCursor::shared().hide();
                // A speech still playing stops with the agent.
                crate::voice::stop_speaking();
            }
            was_down = down;
        }
    });
}

#[cfg(windows)]
mod keyboard {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};

    pub struct EscapeKey;

    impl EscapeKey {
        pub fn open() -> Option<Self> {
            Some(Self)
        }

        pub fn is_down(&mut self) -> Option<bool> {
            Some(unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) } < 0)
        }
    }
}

#[cfg(target_os = "linux")]
mod keyboard {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    /// keysym Escape
    const XK_ESCAPE: u32 = 0xff1b;

    pub struct EscapeKey {
        connection: RustConnection,
        keycode: u8,
    }

    impl EscapeKey {
        /// None without an X display (Wayland-only sessions, headless): no poller.
        pub fn open() -> Option<Self> {
            let (connection, _) = x11rb::connect(None).ok()?;
            let setup = connection.setup();
            let first = setup.min_keycode;
            let count = setup.max_keycode - setup.min_keycode + 1;
            let keycode = connection
                .get_keyboard_mapping(first, count)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .and_then(|mapping| {
                    let per = usize::from(mapping.keysyms_per_keycode.max(1));
                    mapping
                        .keysyms
                        .chunks(per)
                        .position(|chunk| chunk.first().copied() == Some(XK_ESCAPE))
                        .map(|index| first + index as u8)
                })
                // evdev's Escape
                .unwrap_or(9);
            Some(Self { connection, keycode })
        }

        pub fn is_down(&mut self) -> Option<bool> {
            let reply = self.connection.query_keymap().ok()?.reply().ok()?;
            let byte = reply.keys.get(usize::from(self.keycode / 8))?;
            Some(byte & (1 << (self.keycode % 8)) != 0)
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod keyboard {
    pub struct EscapeKey;

    impl EscapeKey {
        pub fn open() -> Option<Self> {
            None
        }

        pub fn is_down(&mut self) -> Option<bool> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StopState;
    use std::time::{Duration, Instant};

    fn ms(base: Instant, offset: u64) -> Instant {
        base + Duration::from_millis(offset)
    }

    #[test]
    fn two_quick_presses_while_working_stop_the_agent() {
        let t = Instant::now();
        let mut state = StopState::default();
        state.begin_call(t);
        assert!(!state.press(ms(t, 100)));
        assert!(state.press(ms(t, 500)));
        assert!(state.is_stopped());
    }

    #[test]
    fn presses_too_far_apart_do_not_stop() {
        let t = Instant::now();
        let mut state = StopState::default();
        state.begin_call(t);
        state.end_call(ms(t, 10));
        assert!(!state.press(ms(t, 100)));
        assert!(!state.press(ms(t, 900)));
        assert!(!state.is_stopped());
        // The second press starts a fresh pair.
        assert!(state.press(ms(t, 1200)));
    }

    #[test]
    fn presses_while_the_agent_is_idle_are_ignored() {
        let t = Instant::now();
        let mut state = StopState::default();
        assert!(!state.press(ms(t, 0)));
        assert!(!state.press(ms(t, 200)));
        state.begin_call(t);
        state.end_call(ms(t, 10));
        // 25 s after the last call: not armed.
        assert!(!state.press(ms(t, 25_000)));
        assert!(!state.press(ms(t, 25_200)));
        assert!(!state.is_stopped());
    }

    #[test]
    fn a_long_running_call_stays_armed() {
        let t = Instant::now();
        let mut state = StopState::default();
        state.begin_call(t);
        assert!(!state.press(ms(t, 28_000)));
        assert!(state.press(ms(t, 28_300)));
    }

    #[test]
    fn the_agents_own_escape_does_not_count() {
        let t = Instant::now();
        let mut state = StopState::default();
        state.begin_call(t);
        state.agent_sent_escape(ms(t, 100));
        assert!(!state.press(ms(t, 120)));
        state.agent_sent_escape(ms(t, 400));
        assert!(!state.press(ms(t, 420)));
        assert!(!state.is_stopped());
        // A real press after the echo window, then another, stops it.
        assert!(!state.press(ms(t, 1_000)));
        assert!(state.press(ms(t, 1_300)));
    }

    #[test]
    fn the_stop_lifts_once_the_agent_has_been_quiet() {
        let t = Instant::now();
        let mut state = StopState::default();
        state.begin_call(t);
        state.press(ms(t, 100));
        state.press(ms(t, 200));
        state.end_call(ms(t, 300));
        // A call 5 s later is still refused (and keeps the stop alive).
        state.begin_call(ms(t, 5_300));
        assert!(state.is_stopped());
        state.end_call(ms(t, 5_400));
        // 15 s of quiet after that call: the next call runs normally.
        state.begin_call(ms(t, 20_400));
        assert!(!state.is_stopped());
    }

    #[test]
    fn a_spoken_stop_lasts_until_the_agent_listens() {
        let t = Instant::now();
        let mut state = StopState { by_voice: true, ..StopState::default() };
        state.begin_call(t);
        state.end_call(ms(t, 10));
        state.begin_call(ms(t, 60_000));
        assert!(state.is_stopped(), "quiet does not lift it");
        assert!(!state.quiet_for(Duration::from_secs(1), ms(t, 90_000)), "a call is running");
        state.end_call(ms(t, 60_010));
        assert!(state.quiet_for(Duration::from_secs(29), ms(t, 90_000)));
        state.by_voice = false;
        assert!(!state.is_stopped());
    }

    #[test]
    fn the_stop_does_not_lift_while_a_call_is_running() {
        let t = Instant::now();
        let mut state = StopState::default();
        state.begin_call(t);
        state.press(ms(t, 100));
        state.press(ms(t, 200));
        // run_steps-style nested check: still inside the call.
        state.begin_call(ms(t, 60_000));
        assert!(state.is_stopped());
    }
}
