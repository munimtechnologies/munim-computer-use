//! The 0.19 desktop tools that need no accessibility tree of their own:
//! mouse buttons and modifier keys for pointer actions, the portable names of
//! accessibility actions, menu-path matching, the window list and window
//! changes, quitting an app, and `wait_for`'s polling. The parts that do need
//! the tree (perform_action, invoke_menu) live in each backend.
//!
//! Same rules and wording as the macOS server (`main.swift`).

use std::time::{Duration, Instant};

use crate::platform::outline::has_silent_window;
use crate::platform::{DesktopError, NOT_RESPONDING, Result};
#[cfg(any(windows, target_os = "linux"))]
use crate::policy::Access;

// ── Buttons and modifiers ──────────────────────────────────────────────────

/// The mouse button of a click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Button {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.map(|raw| raw.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("left") => Ok(Self::Left),
            Some("middle") => Ok(Self::Middle),
            Some("right") => Ok(Self::Right),
            Some(other) => Err(DesktopError::new(format!("unknown button '{other}' — use left, middle or right"))),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }
}

/// Modifier keys held during a pointer action. Off macOS `cmd` means Ctrl, as
/// in the browser tools: shift-click and ctrl-click are what multi-select and
/// range-select are on Windows and Linux.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    /// `cmd` was asked for and sent as Ctrl.
    pub cmd_as_ctrl: bool,
}

impl Mods {
    pub fn is_empty(self) -> bool {
        !(self.ctrl || self.shift || self.alt)
    }

    /// From the tool's `modifiers` array.
    pub fn parse(values: Option<&serde_json::Value>) -> Result<Self> {
        let mut mods = Self::default();
        let Some(values) = values.filter(|value| !value.is_null()) else {
            return Ok(mods);
        };
        let list = values
            .as_array()
            .ok_or_else(|| DesktopError::new("modifiers must be a list such as [\"shift\"]"))?;
        for value in list {
            let name = value
                .as_str()
                .ok_or_else(|| DesktopError::new("modifiers must be a list of names: cmd, ctrl, alt, shift"))?;
            match name.trim().to_ascii_lowercase().as_str() {
                "cmd" | "command" | "meta" | "super" | "win" => {
                    mods.ctrl = true;
                    mods.cmd_as_ctrl = true;
                }
                "ctrl" | "control" => mods.ctrl = true,
                "shift" => mods.shift = true,
                "alt" | "option" => mods.alt = true,
                other => {
                    return Err(DesktopError::new(format!(
                        "unsupported modifier '{other}' — use cmd, ctrl, alt or shift"
                    )));
                }
            }
        }
        Ok(mods)
    }

    /// `shift+ctrl`, in a fixed order; empty for none.
    pub fn label(self) -> String {
        let mut parts = Vec::new();
        if self.shift {
            parts.push("shift");
        }
        if self.ctrl {
            parts.push("ctrl");
        }
        if self.alt {
            parts.push("alt");
        }
        parts.join("+")
    }

    /// The `MK_SHIFT` / `MK_CONTROL` bits mouse window messages carry. Alt has
    /// no bit: a click with Alt needs the real key.
    pub fn mk_bits(self) -> usize {
        (if self.shift { 0x0004 } else { 0 }) | (if self.ctrl { 0x0008 } else { 0 })
    }
}

/// What a click with a button and modifiers says about them: ` (shift+ctrl,
/// middle)`, plus a note when cmd was sent as Ctrl. Empty for a plain click.
pub fn describe_extras(button: Button, mods: Mods) -> String {
    let mut parts = Vec::new();
    let label = mods.label();
    if !label.is_empty() {
        parts.push(label);
    }
    if button != Button::Left {
        parts.push(button.name().to_string());
    }
    let mut out = if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) };
    if mods.cmd_as_ctrl {
        out.push_str(" — cmd was sent as Ctrl, its equivalent here");
    }
    out
}

/// `click_count` for a double or triple click, after the extras.
pub fn count_suffix(count: u32) -> String {
    if count > 1 { format!(" x{count}") } else { String::new() }
}

// ── Accessibility actions ──────────────────────────────────────────────────

/// The portable names perform_action takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementAction {
    Press,
    ShowMenu,
    Increment,
    Decrement,
    Expand,
    Collapse,
    Toggle,
    Select,
    ScrollIntoView,
    Confirm,
    Cancel,
    Raise,
}

pub const ALL_ACTIONS: [ElementAction; 12] = [
    ElementAction::Press,
    ElementAction::ShowMenu,
    ElementAction::Increment,
    ElementAction::Decrement,
    ElementAction::Expand,
    ElementAction::Collapse,
    ElementAction::Toggle,
    ElementAction::Select,
    ElementAction::ScrollIntoView,
    ElementAction::Confirm,
    ElementAction::Cancel,
    ElementAction::Raise,
];

impl ElementAction {
    pub fn parse(raw: &str) -> Result<Self> {
        let wanted = raw.trim().to_ascii_lowercase().replace([' ', '-'], "_");
        ALL_ACTIONS.into_iter().find(|action| action.name() == wanted).ok_or_else(|| {
            DesktopError::new(format!(
                "unknown action '{raw}' — use one of: {}",
                ALL_ACTIONS.iter().map(|action| action.name()).collect::<Vec<_>>().join(", ")
            ))
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::ShowMenu => "show_menu",
            Self::Increment => "increment",
            Self::Decrement => "decrement",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Toggle => "toggle",
            Self::Select => "select",
            Self::ScrollIntoView => "scroll_into_view",
            Self::Confirm => "confirm",
            Self::Cancel => "cancel",
            Self::Raise => "raise",
        }
    }

    /// What the result says was done.
    pub fn past(self) -> &'static str {
        match self {
            Self::Press => "pressed",
            Self::ShowMenu => "opened the context menu of",
            Self::Increment => "incremented",
            Self::Decrement => "decremented",
            Self::Expand => "expanded",
            Self::Collapse => "collapsed",
            Self::Toggle => "toggled",
            Self::Select => "selected",
            Self::ScrollIntoView => "scrolled into view",
            Self::Confirm => "confirmed",
            Self::Cancel => "cancelled",
            Self::Raise => "raised the window of",
        }
    }
}

/// The error for an action an element does not support, listing the ones it does.
pub fn unsupported_action(action: ElementAction, id: u32, role: &str, name: &str, supported: &[ElementAction]) -> DesktopError {
    let list = if supported.is_empty() {
        "none of the actions perform_action knows — use click or set_value".to_string()
    } else {
        supported.iter().map(|action| action.name()).collect::<Vec<_>>().join(", ")
    };
    DesktopError::new(format!(
        "{} is not supported by e{id} ({role} \"{}\"); it supports: {list}",
        action.name(),
        crate::platform::outline::truncate(name, 60)
    ))
}

// ── Menus ──────────────────────────────────────────────────────────────────

/// A menu title as invoke_menu compares it: trimmed, lower case, without a
/// trailing ellipsis, without an `&` access-key marker or a tab-separated
/// shortcut ("&Save\tCtrl+S" is "save"). `access_keys` is false for what the
/// agent asked for: an `&` there is a real ampersand.
fn key_of(title: &str, access_keys: bool) -> String {
    let title = title.split('\t').next().unwrap_or(title);
    let mut text = String::with_capacity(title.len());
    let mut chars = title.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '&' && access_keys {
            // "&&" is a literal ampersand.
            if chars.peek() == Some(&'&') {
                chars.next();
                text.push('&');
            }
            continue;
        }
        text.push(ch);
    }
    let text = text.trim();
    let text = text.strip_suffix('…').or_else(|| text.strip_suffix("...")).unwrap_or(text);
    text.trim().to_lowercase()
}

/// Whether a menu item's title is the one asked for.
pub fn menu_matches(title: &str, wanted: &str) -> bool {
    let key = key_of(title, true);
    !key.is_empty() && key == key_of(wanted, false)
}

/// Check invoke_menu's path argument: 1 to 6 nonblank titles.
pub fn menu_path(value: Option<&serde_json::Value>) -> Result<Vec<String>> {
    let list = value
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| DesktopError::new("path must be a list of menu titles, such as [\"File\", \"Save As…\"]"))?;
    if list.is_empty() || list.len() > 6 {
        return Err(DesktopError::new("path must hold 1 to 6 menu titles, from the menu bar down to the item"));
    }
    list.iter()
        .map(|item| {
            item.as_str()
                .filter(|title| !title.trim().is_empty())
                .map(|title| title.trim().to_string())
                .ok_or_else(|| DesktopError::new("each entry in path must be a nonblank menu title"))
        })
        .collect()
}

/// `File → Export…`
pub fn menu_trail(path: &[String]) -> String {
    path.join(" → ")
}

/// The error for a title not found at one level of the menu.
pub fn menu_missing(wanted: &str, parent: Option<&str>, there: &[String]) -> DesktopError {
    let place = match parent {
        Some(parent) => format!("under \"{parent}\""),
        None => "in the menu bar".to_string(),
    };
    let names: Vec<&str> = there.iter().map(String::as_str).filter(|name| !name.trim().is_empty()).collect();
    let listed = if names.is_empty() { "(nothing readable)".to_string() } else { names.join(", ") };
    DesktopError::new(format!("no menu item \"{wanted}\" {place}; there: {listed}"))
}

// ── Windows (list_windows / set_window) ────────────────────────────────────

/// One window as list_windows reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowRow {
    pub id: u64,
    pub app: String,
    pub app_id: String,
    pub pid: u32,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
    pub maximized: bool,
    pub front: bool,
}

/// `w<ID> <App> (pid N) "<title>" at (x, y) w×h[, minimized][, front]`
pub fn window_line(row: &WindowRow) -> String {
    let mut line = format!(
        "w{} {} (pid {}) \"{}\" at ({}, {}) {}×{}",
        row.id,
        row.app,
        row.pid,
        crate::platform::outline::truncate(&row.title, 80),
        row.x,
        row.y,
        row.width,
        row.height
    );
    if row.minimized {
        line.push_str(", minimized");
    } else if row.maximized {
        line.push_str(", maximized");
    }
    if row.front {
        line.push_str(", front");
    }
    line
}

/// Whether a window belongs to the app list_windows was asked about: a pid,
/// or a name or id (exact, or a substring), the way list_apps names apps.
pub fn window_matches_app(row: &WindowRow, query: &str) -> bool {
    let query = query.trim();
    if let Ok(pid) = query.parse::<u32>() {
        return row.pid == pid;
    }
    let wanted = query.to_lowercase();
    let name = row.app.to_lowercase();
    row.app_id == wanted
        || name.contains(&wanted)
        || crate::apps::accessible_name(row.pid).is_some_and(|shown| shown.to_lowercase().contains(&wanted))
}

/// The whole list_windows reply: lines in front-to-back order of the
/// enumeration, then a note for windows the user's rules hid.
pub fn format_window_list(rows: &[WindowRow], hidden: usize, app: Option<&str>) -> String {
    let mut out = if rows.is_empty() {
        match app {
            Some(app) => format!("no open windows for '{app}' — call list_apps to see what is running"),
            None => "no open app windows".to_string(),
        }
    } else {
        rows.iter().map(window_line).collect::<Vec<_>>().join("\n")
    };
    if hidden > 0 {
        out.push_str(&format!(
            "\n({hidden} window{} of apps the user's rules block or ask about first {} left out)",
            if hidden == 1 { "" } else { "s" },
            if hidden == 1 { "is" } else { "are" }
        ));
    }
    out
}

/// set_window's arguments.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowChange {
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub state: Option<WindowState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowState {
    Normal,
    Minimize,
    Maximize,
    Close,
}

impl WindowChange {
    pub fn parse(args: &serde_json::Value) -> Result<Self> {
        let number = |key: &str| -> Result<Option<f64>> {
            match args.get(key).filter(|value| !value.is_null()) {
                None => Ok(None),
                Some(value) => value
                    .as_f64()
                    .filter(|value| value.is_finite() && value.abs() < 1.0e6)
                    .map(Some)
                    .ok_or_else(|| DesktopError::new(format!("{key} must be a number of screen points"))),
            }
        };
        let state = match args.get("state").and_then(serde_json::Value::as_str).map(|s| s.trim().to_ascii_lowercase()) {
            None => None,
            Some(state) => Some(match state.as_str() {
                "normal" | "restore" => WindowState::Normal,
                "minimize" | "minimise" => WindowState::Minimize,
                "maximize" | "maximise" | "zoom" => WindowState::Maximize,
                "close" => WindowState::Close,
                other => {
                    return Err(DesktopError::new(format!(
                        "unknown state '{other}' — use normal, minimize, maximize or close"
                    )));
                }
            }),
        };
        let change = Self { x: number("x")?, y: number("y")?, width: number("width")?, height: number("height")?, state };
        if change.x.is_some() != change.y.is_some() {
            return Err(DesktopError::new("give x and y together to move a window"));
        }
        for (key, value) in [("width", change.width), ("height", change.height)] {
            if value.is_some_and(|value| value < 1.0) {
                return Err(DesktopError::new(format!("{key} must be at least 1 point")));
            }
        }
        let geometry = change.x.is_some() || change.width.is_some() || change.height.is_some();
        if !geometry && change.state.is_none() {
            return Err(DesktopError::new("say what to change: x and y, width and/or height, or state"));
        }
        if geometry && matches!(change.state, Some(WindowState::Minimize | WindowState::Maximize | WindowState::Close)) {
            return Err(DesktopError::new(
                "moving or resizing goes with state normal or no state, not minimize, maximize or close",
            ));
        }
        Ok(change)
    }

    pub fn moves(&self) -> bool {
        self.x.is_some() || self.width.is_some() || self.height.is_some()
    }
}

/// `w<ID> is now at (x, y) w×h[, minimized|, maximized]`
pub fn window_now(id: u64, frame: (i32, i32, i32, i32), minimized: bool, maximized: bool) -> String {
    let (x, y, width, height) = frame;
    let state = if minimized {
        ", minimized"
    } else if maximized {
        ", maximized"
    } else {
        ""
    };
    format!("w{id} is now at ({x}, {y}) {width}×{height}{state}")
}

/// The windows on screen now, as list_windows reports them. xcap enumerates
/// the same windows list_apps groups, so pids and names agree with it.
#[cfg(any(windows, target_os = "linux"))]
pub fn window_rows() -> Result<Vec<WindowRow>> {
    let windows = std::panic::catch_unwind(xcap::Window::all)
        .map_err(|_| DesktopError::new("window enumeration is not supported by this display server"))?
        .map_err(|error| DesktopError::new(format!("failed to enumerate windows: {error}")))?;
    let own = std::process::id();
    let mut rows = Vec::new();
    for window in windows {
        let pid = window.pid().unwrap_or(0);
        if pid == 0 || pid == own {
            continue;
        }
        let (width, height) = (window.width().unwrap_or(0), window.height().unwrap_or(0));
        if width == 0 || height == 0 {
            continue;
        }
        let title = window.title().unwrap_or_default();
        // Untitled windows are popups, tooltips and shadows, not app windows.
        if title.trim().is_empty() {
            continue;
        }
        let Ok(id) = window.id() else { continue };
        let app = window
            .app_name()
            .ok()
            .map(|name| crate::apps::readable_app_name(&name))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("pid {pid}"));
        rows.push(WindowRow {
            id: u64::from(id),
            app_id: app.to_lowercase().replace(' ', "-"),
            app,
            pid,
            title,
            x: window.x().unwrap_or(0),
            y: window.y().unwrap_or(0),
            width,
            height,
            minimized: window.is_minimized().unwrap_or(false),
            maximized: window.is_maximized().unwrap_or(false),
            front: window.is_focused().unwrap_or(false),
        });
    }
    Ok(rows)
}

/// list_windows: every app window (or one app's), minus those of apps the
/// user's rules block.
#[cfg(any(windows, target_os = "linux"))]
pub fn list_windows(app: Option<&str>) -> Result<String> {
    let app = app.map(str::trim).filter(|app| !app.is_empty());
    let mut rows = window_rows()?;
    if let Some(app) = app {
        rows.retain(|row| window_matches_app(row, app));
    }
    let before = rows.len();
    // Naming an app may prompt for it; listing everything never does.
    rows.retain(|row| match app {
        Some(_) => crate::policy::check_running(row.pid, &row.app, &row.app_id, Access::Read).is_ok(),
        None => crate::policy::listing_note(row.pid, &row.app, &row.app_id).is_none(),
    });
    let hidden = before - rows.len();
    Ok(format_window_list(&rows, hidden, app))
}

/// The window list_windows listed with this id, for set_window's policy check
/// and messages.
#[cfg(any(windows, target_os = "linux"))]
pub fn window_row(id: u64) -> Result<WindowRow> {
    window_rows()?.into_iter().find(|row| row.id == id).ok_or_else(|| {
        DesktopError::new(format!("no open window w{id} — call list_windows for current ids"))
    })
}

/// set_window: apply the user's app rules, then the platform change.
#[cfg(any(windows, target_os = "linux"))]
pub fn set_window(id: u64, change: &WindowChange) -> Result<String> {
    let row = window_row(id)?;
    crate::policy::check_running(row.pid, &row.app, &row.app_id, Access::Act)?;
    sys::set_window(id, &row, change)
}

// ── Quitting ───────────────────────────────────────────────────────────────

/// Processes quit_app refuses whatever is asked: the desktop shell and the
/// session's own plumbing. Lower case, without `.exe`.
const PROTECTED: [&str; 34] = [
    // Windows
    "explorer", "dwm", "csrss", "winlogon", "wininit", "lsass", "services", "smss", "sihost", "fontdrvhost",
    "shellexperiencehost", "startmenuexperiencehost", "searchhost", "searchapp", "textinputhost", "ctfmon",
    "applicationframehost",
    // Linux
    "gnome-shell", "plasmashell", "kwin_x11", "kwin_wayland", "mutter", "xfwm4", "xfce4-panel", "xfdesktop",
    "xorg", "xwayland", "xvfb", "systemd", "gdm", "sddm", "lightdm", "bspwm", "openbox",
];

/// Why quit_app will not quit this process, or None. `name` is the process's
/// executable name; `ancestors` are this server's parent, grandparent and so
/// on (the MCP client and whatever started it).
pub fn quit_refusal(pid: u32, name: &str, own_pid: u32, ancestors: &[u32]) -> Option<String> {
    if pid == own_pid {
        return Some("that is this server itself".to_string());
    }
    if ancestors.contains(&pid) {
        return Some(format!(
            "{name} (pid {pid}) is running this agent — quitting it would end the conversation"
        ));
    }
    let base = name.trim().to_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    if PROTECTED.contains(&base) {
        return Some(format!("{name} is part of the desktop itself, not an app to quit"));
    }
    None
}

/// This process's parent, grandparent and so on, from a process table of
/// (pid, parent, name). Stops at a cycle, pid 0 or 32 levels.
pub fn ancestors(table: &[(u32, u32, String)], own: u32) -> Vec<u32> {
    let mut chain = Vec::new();
    let mut current = own;
    for _ in 0..32 {
        let Some((_, parent, _)) = table.iter().find(|(pid, _, _)| *pid == current) else { break };
        if *parent == 0 || *parent == current || chain.contains(parent) {
            break;
        }
        chain.push(*parent);
        current = *parent;
    }
    chain
}

/// Whether a process name is ApplicationFrameHost, which hosts every Store
/// app's window on Windows.
pub fn is_frame_host(name: &str) -> bool {
    let base = name.trim().to_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base) == "applicationframehost"
}

/// What quit_app says when the app is still there after asking.
pub fn still_running(app: &str) -> String {
    format!(
        "asked {app} to quit; it is still running (it may be asking to save changes) — answer its dialog, or pass \
         force: true to end it without saving"
    )
}

/// quit_app on Windows and Linux.
#[cfg(any(windows, target_os = "linux"))]
pub fn quit_app(pid: u32, label: &str, title_hint: Option<&str>, force: bool) -> Result<String> {
    let table = crate::bridge_diag::process_table();
    let Some(name) = table.iter().find(|(id, _, _)| *id == pid).map(|(_, _, name)| name.clone()) else {
        return Err(DesktopError::new(format!("no running process has pid {pid} — call list_apps")));
    };
    let ancestors = ancestors(&table, std::process::id());
    // A Store app's window is hosted by ApplicationFrameHost, which hosts every
    // other Store app's too: close just this app's windows, never end it.
    if is_frame_host(&name) {
        return sys::close_hosted(pid, label, title_hint, force);
    }
    if let Some(reason) = quit_refusal(pid, &name, std::process::id(), &ancestors) {
        return Err(DesktopError::new(format!("refusing to quit: {reason}")));
    }
    sys::request_quit(pid)?;
    if sys::wait_exit(pid, Duration::from_secs(3)) {
        return Ok(format!("quit {label}"));
    }
    if !force {
        return Ok(still_running(label));
    }
    sys::kill(pid)?;
    if sys::wait_exit(pid, Duration::from_secs(2)) {
        Ok(format!("{label} did not quit within 3 s, so it was ended (unsaved work is lost)"))
    } else {
        Err(DesktopError::new(format!("could not end {label} (pid {pid}) — it may run at a higher privilege")))
    }
}

// ── wait_for ───────────────────────────────────────────────────────────────

/// What wait_for waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitState {
    Appear,
    Gone,
}

impl WaitState {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.map(|raw| raw.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("appear") | Some("appears") => Ok(Self::Appear),
            Some("gone") | Some("disappear") => Ok(Self::Gone),
            Some(other) => Err(DesktopError::new(format!("unknown state '{other}' — use appear or gone"))),
        }
    }

    pub fn verb(self) -> &'static str {
        match self {
            Self::Appear => "appear",
            Self::Gone => "be gone",
        }
    }
}

/// How many elements a filtered get_app_state listing matched, from its
/// `filter: "…" — N matching element(s)` line.
pub fn match_count(listing: &str) -> Option<usize> {
    let line = listing.lines().find(|line| line.starts_with("filter: "))?;
    let after = line.rsplit_once(" — ")?.1;
    after.split_whitespace().next()?.parse().ok()
}

/// The matching lines of a filtered listing (everything after its filter line
/// that is an element, not a section header or note).
pub fn matching_lines(listing: &str) -> Vec<&str> {
    listing
        .lines()
        .skip_while(|line| !line.starts_with("filter: "))
        .skip(1)
        .filter(|line| line.contains("[e") && !line.starts_with("── ") && !line.starts_with("note:"))
        .collect()
}

/// Poll `probe` (a filtered read returning its listing) every `interval` until
/// the condition holds or `timeout` passes. Checks once even at 0 ms. `stopped`
/// ends the wait early (the user pressed Escape twice). Returns the elapsed
/// time and the last listing, or an error to show the model.
pub fn poll_until(
    state: WaitState,
    timeout: Duration,
    interval: Duration,
    mut probe: impl FnMut() -> Result<String>,
    stopped: impl Fn() -> bool,
) -> std::result::Result<(Duration, String), PollEnd> {
    let started = Instant::now();
    loop {
        if stopped() {
            return Err(PollEnd::Stopped);
        }
        let listing = match probe() {
            // An app can freeze while it loads, which is what a wait is for.
            Err(error) if error.0.contains(NOT_RESPONDING) && started.elapsed() < timeout => {
                std::thread::sleep(interval.min(timeout.saturating_sub(started.elapsed())));
                continue;
            }
            result => result.map_err(PollEnd::Failed)?,
        };
        let count = match_count(&listing).unwrap_or(0);
        let done = match state {
            WaitState::Appear => count > 0,
            // A window that did not answer may still show it.
            WaitState::Gone => count == 0 && !has_silent_window(&listing),
        };
        let elapsed = started.elapsed();
        if done {
            return Ok((elapsed, listing));
        }
        if elapsed >= timeout {
            return Err(PollEnd::TimedOut(elapsed, listing));
        }
        std::thread::sleep(interval.min(timeout.saturating_sub(elapsed)).max(Duration::from_millis(1)));
    }
}

/// Why poll_until ended without the condition.
pub enum PollEnd {
    Stopped,
    Failed(DesktopError),
    TimedOut(Duration, String),
}

/// The timeout error wait_for returns.
pub fn wait_timeout_text(state: WaitState, query: &str, app: &str, elapsed: Duration, listing: &str) -> String {
    let mut text = format!(
        "timed out after {} ms waiting for \"{query}\" to {} in {app}",
        elapsed.as_millis(),
        state.verb()
    );
    match state {
        WaitState::Appear => {
            text.push_str(" — nothing matched");
            if listing.contains("off-screen elements were not searched") {
                text.push_str(" on screen; pass offscreen: true to search content scrolled out of view too");
            }
        }
        WaitState::Gone => {
            let still = matching_lines(listing);
            if !still.is_empty() {
                text.push_str(" — still there:\n");
                text.push_str(&still.into_iter().take(10).collect::<Vec<_>>().join("\n"));
            }
        }
    }
    if has_silent_window(listing)
        && let Some(note) = listing.lines().find(|line| has_silent_window(line))
    {
        text.push('\n');
        text.push_str(note);
    }
    text
}

// ── launch_app open / args ─────────────────────────────────────────────────

/// Check launch_app's `open` (files that exist, or URLs with a scheme) and
/// `args`.
pub fn launch_extras(args: &serde_json::Value) -> Result<(Vec<String>, Vec<String>)> {
    let strings = |key: &str, most: usize| -> Result<Vec<String>> {
        match args.get(key).filter(|value| !value.is_null()) {
            None => Ok(Vec::new()),
            Some(value) => {
                let list = value
                    .as_array()
                    .ok_or_else(|| DesktopError::new(format!("{key} must be a list of strings")))?;
                if list.len() > most {
                    return Err(DesktopError::new(format!("{key} takes at most {most} entries")));
                }
                list.iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| DesktopError::new(format!("{key} must be a list of strings")))
                    })
                    .collect()
            }
        }
    };
    let open = strings("open", 20)?;
    for item in &open {
        if !is_url(item) && !std::path::Path::new(item).exists() {
            return Err(DesktopError::new(format!(
                "nothing to open at '{item}' — give an existing file path, or a URL with its scheme (https://…)"
            )));
        }
    }
    Ok((open, strings("args", 50)?))
}

/// A URL with a scheme, such as `https://…` or `mailto:…`. A Windows drive
/// letter (`C:\…`) is a path, not a scheme.
pub fn is_url(item: &str) -> bool {
    match item.split_once(':') {
        Some((scheme, rest)) => {
            scheme.len() > 1
                && scheme.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic())
                && scheme.chars().all(|ch| ch.is_ascii_alphanumeric() || "+-.".contains(ch))
                && !rest.is_empty()
        }
        None => false,
    }
}

/// One Windows command line from separate arguments, quoted the way
/// CommandLineToArgvW reads them back.
pub fn windows_command_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
                return arg.clone();
            }
            let mut out = String::from("\"");
            let mut backslashes = 0;
            for ch in arg.chars() {
                match ch {
                    '\\' => backslashes += 1,
                    '"' => {
                        out.push_str(&"\\".repeat(backslashes * 2 + 1));
                        out.push('"');
                        backslashes = 0;
                    }
                    other => {
                        out.push_str(&"\\".repeat(backslashes));
                        backslashes = 0;
                        out.push(other);
                    }
                }
            }
            out.push_str(&"\\".repeat(backslashes * 2));
            out.push('"');
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ── Platform parts ─────────────────────────────────────────────────────────

#[cfg(windows)]
#[path = "desktop_extra_windows.rs"]
pub mod sys;

#[cfg(target_os = "linux")]
#[path = "desktop_extra_linux.rs"]
pub mod sys;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn buttons_and_modifiers_parse_and_describe() {
        assert_eq!(Button::parse(None).unwrap(), Button::Left);
        assert_eq!(Button::parse(Some("Middle")).unwrap(), Button::Middle);
        assert!(Button::parse(Some("back")).is_err());
        let mods = Mods::parse(Some(&json!(["shift", "cmd"]))).unwrap();
        assert!(mods.shift && mods.ctrl && mods.cmd_as_ctrl && !mods.alt);
        assert_eq!(mods.label(), "shift+ctrl");
        assert_eq!(mods.mk_bits(), 0x000C);
        assert!(Mods::parse(Some(&json!(["hyper"]))).is_err());
        assert!(Mods::parse(Some(&json!("shift"))).is_err());
        assert!(Mods::parse(None).unwrap().is_empty());
        assert!(Mods::parse(Some(&json!(null))).unwrap().is_empty());
        assert_eq!(describe_extras(Button::Left, Mods::default()), "");
        assert_eq!(
            describe_extras(Button::Middle, Mods { shift: true, ..Mods::default() }),
            " (shift, middle)"
        );
        assert!(describe_extras(Button::Left, mods).ends_with("cmd was sent as Ctrl, its equivalent here"));
        assert_eq!(count_suffix(1), "");
        assert_eq!(count_suffix(2), " x2");
    }

    #[test]
    fn actions_take_the_portable_names() {
        assert_eq!(ElementAction::parse("scroll_into_view").unwrap(), ElementAction::ScrollIntoView);
        assert_eq!(ElementAction::parse("Show Menu").unwrap(), ElementAction::ShowMenu);
        let error = ElementAction::parse("wiggle").unwrap_err().0;
        assert!(error.contains("press, show_menu"), "{error}");
        let error = unsupported_action(ElementAction::Expand, 4, "Button", "OK", &[ElementAction::Press]).0;
        assert_eq!(error, "expand is not supported by e4 (Button \"OK\"); it supports: press");
        assert!(unsupported_action(ElementAction::Expand, 4, "Text", "", &[]).0.contains("use click or set_value"));
    }

    #[test]
    fn menu_titles_match_without_case_ellipsis_or_access_keys() {
        assert!(menu_matches("Save As…", "save as"));
        assert!(menu_matches("Save As...", "Save As…"));
        assert!(menu_matches("&File", "file"));
        assert!(menu_matches("&Save\tCtrl+S", "Save"));
        assert!(menu_matches("Fish && Chips", "fish & chips"));
        assert!(!menu_matches("Save", "Save As"));
        assert!(!menu_matches("", ""));
        assert_eq!(menu_path(Some(&json!(["File", " Export… "]))).unwrap(), vec!["File", "Export…"]);
        assert!(menu_path(Some(&json!([]))).is_err());
        assert!(menu_path(Some(&json!(["a", "b", "c", "d", "e", "f", "g"]))).is_err());
        assert!(menu_path(Some(&json!(["File", " "]))).is_err());
        assert!(menu_path(None).is_err());
        assert_eq!(menu_trail(&["File".into(), "Export…".into()]), "File → Export…");
        let error = menu_missing("Exprt", Some("File"), &["New".into(), "".into(), "Open…".into()]).0;
        assert_eq!(error, "no menu item \"Exprt\" under \"File\"; there: New, Open…");
        assert!(menu_missing("Fiel", None, &[]).0.contains("in the menu bar; there: (nothing readable)"));
    }

    fn row(id: u64, app: &str, pid: u32) -> WindowRow {
        WindowRow {
            id,
            app: app.into(),
            app_id: app.to_lowercase().replace(' ', "-"),
            pid,
            title: format!("{app} window"),
            x: 10,
            y: -5,
            width: 800,
            height: 600,
            minimized: false,
            maximized: false,
            front: false,
        }
    }

    #[test]
    fn window_lines_read_at_a_glance() {
        let mut first = row(66, "Visual Studio Code", 4);
        first.front = true;
        assert_eq!(window_line(&first), "w66 Visual Studio Code (pid 4) \"Visual Studio Code window\" at (10, -5) 800×600, front");
        let mut second = row(7, "Notepad", 9);
        second.minimized = true;
        second.maximized = true;
        assert!(window_line(&second).ends_with("800×600, minimized"), "minimized wins over maximized");
        assert!(window_matches_app(&first, "4"));
        assert!(window_matches_app(&first, "visual studio"));
        assert!(window_matches_app(&first, "visual-studio-code"));
        assert!(!window_matches_app(&first, "notepad"));
        let listed = format_window_list(&[first, second], 1, None);
        assert_eq!(listed.lines().count(), 3);
        assert!(listed.ends_with("(1 window of apps the user's rules block or ask about first is left out)"));
        assert!(format_window_list(&[], 0, Some("Foo")).contains("no open windows for 'Foo'"));
        assert_eq!(window_now(5, (1, 2, 3, 4), false, true), "w5 is now at (1, 2) 3×4, maximized");
    }

    #[test]
    fn window_changes_are_checked_before_anything_moves() {
        let change = WindowChange::parse(&json!({ "x": 10, "y": 20, "width": 640 })).unwrap();
        assert_eq!(change.x, Some(10.0));
        assert_eq!(change.height, None);
        assert!(change.moves());
        assert_eq!(WindowChange::parse(&json!({ "state": "Minimize" })).unwrap().state, Some(WindowState::Minimize));
        assert!(WindowChange::parse(&json!({ "x": 10 })).is_err(), "x without y");
        assert!(WindowChange::parse(&json!({})).is_err(), "nothing to change");
        assert!(WindowChange::parse(&json!({ "width": 0 })).is_err());
        assert!(WindowChange::parse(&json!({ "state": "fullscreen" })).is_err());
        assert!(WindowChange::parse(&json!({ "width": 500, "state": "close" })).is_err());
        assert!(WindowChange::parse(&json!({ "width": 500, "state": "normal" })).is_ok());
        assert!(WindowChange::parse(&json!({ "x": "left", "y": 0 })).is_err());
    }

    #[test]
    fn quitting_refuses_this_server_its_client_and_the_desktop() {
        assert!(quit_refusal(10, "x", 10, &[]).unwrap().contains("this server"));
        assert!(quit_refusal(20, "Code.exe", 10, &[20, 1]).unwrap().contains("running this agent"));
        assert!(quit_refusal(30, "explorer.exe", 10, &[]).unwrap().contains("part of the desktop"));
        assert!(quit_refusal(30, "gnome-shell", 10, &[]).is_some());
        assert!(quit_refusal(31, "ApplicationFrameHost.exe", 10, &[]).is_some());
        assert!(quit_refusal(40, "CalculatorApp.exe", 10, &[20]).is_none());
        assert!(still_running("Paint").contains("pass force: true"));
        let table = vec![(10, 5, "server".to_string()), (5, 3, "node".into()), (3, 1, "Code.exe".into()), (1, 0, "init".into())];
        assert_eq!(ancestors(&table, 10), vec![5, 3, 1]);
        assert_eq!(ancestors(&[(7, 7, "loop".to_string())], 7), Vec::<u32>::new());
        assert!(is_frame_host("ApplicationFrameHost.exe"));
        assert!(!is_frame_host("CalculatorApp.exe"));
    }

    #[test]
    fn wait_for_reads_the_match_count_and_polls_until_it_holds() {
        let listing = |n: usize| {
            format!(
                "App: Calc (pid 1)\nwindow: Calc\nfilter: \"Display\" — {n} matching element{}\n  [e9] Text \"Display is 3\"",
                if n == 1 { "" } else { "s" }
            )
        };
        assert_eq!(match_count(&listing(1)), Some(1));
        assert_eq!(match_count(&listing(12)), Some(12));
        assert_eq!(match_count("no filter here"), None);
        assert_eq!(matching_lines(&listing(1)), vec!["  [e9] Text \"Display is 3\""]);

        let mut calls = 0;
        let (_, last) = poll_until(WaitState::Appear, Duration::from_secs(2), Duration::from_millis(5), || {
            calls += 1;
            Ok(listing(if calls >= 3 { 1 } else { 0 }))
        }, || false)
        .ok()
        .expect("appears on the third read");
        assert_eq!(calls, 3);
        assert_eq!(match_count(&last), Some(1));

        let gone = poll_until(WaitState::Gone, Duration::from_secs(1), Duration::from_millis(5), || Ok(listing(0)), || false);
        assert!(gone.is_ok());

        match poll_until(WaitState::Appear, Duration::from_millis(30), Duration::from_millis(5), || Ok(listing(0)), || false) {
            Err(PollEnd::TimedOut(elapsed, _)) => assert!(elapsed >= Duration::from_millis(30)),
            _ => panic!("expected a timeout"),
        }
        // An app that is frozen at first is waited for, but not past the timeout.
        let frozen = || DesktopError::new(format!("Calc {NOT_RESPONDING}"));
        let mut calls = 0;
        let thawed = poll_until(WaitState::Appear, Duration::from_secs(2), Duration::from_millis(5), || {
            calls += 1;
            if calls >= 3 { Ok(listing(1)) } else { Err(frozen()) }
        }, || false);
        assert!(thawed.is_ok());
        let stuck = poll_until(WaitState::Gone, Duration::from_millis(30), Duration::from_millis(5), || Err(frozen()), || false);
        assert!(matches!(stuck, Err(PollEnd::Failed(_))), "no answer is not the same as gone");
        // Nothing found in an app that did not answer is not "gone".
        let unread = |note: &str| format!("Calc (pid 1), 1 window(s)\n{note}\nfilter: \"x\" — 0 matching elements");
        let hung = unread(&crate::platform::outline::silent_note(&[0]));
        let stuck = poll_until(WaitState::Gone, Duration::from_millis(30), Duration::from_millis(5), || Ok(hung.clone()), || false);
        assert!(matches!(stuck, Err(PollEnd::TimedOut(..))));
        assert!(wait_timeout_text(WaitState::Gone, "x", "Calc", Duration::ZERO, &hung).contains("is not responding"));
        let mut once = 0;
        let zero = poll_until(WaitState::Appear, Duration::ZERO, Duration::from_millis(5), || {
            once += 1;
            Ok(listing(0))
        }, || false);
        assert!(matches!(zero, Err(PollEnd::TimedOut(..))));
        assert_eq!(once, 1, "0 ms checks exactly once");
        assert!(matches!(
            poll_until(WaitState::Appear, Duration::from_secs(1), Duration::from_millis(5), || Ok(listing(0)), || true),
            Err(PollEnd::Stopped)
        ));
        let text = wait_timeout_text(WaitState::Gone, "Display", "Calc", Duration::from_millis(500), &listing(1));
        assert!(text.starts_with("timed out after 500 ms waiting for \"Display\" to be gone in Calc — still there:"), "{text}");
        assert!(wait_timeout_text(WaitState::Appear, "x", "Calc", Duration::from_millis(5), "").ends_with("nothing matched"));
        let skipped = "(no on-screen element matches; off-screen elements were not searched: pass offscreen=true to include them)";
        assert!(wait_timeout_text(WaitState::Appear, "x", "Calc", Duration::from_millis(5), skipped).contains("pass offscreen: true"));
        assert!(WaitState::parse(Some("vanish")).is_err());
    }

    #[test]
    fn launch_extras_check_paths_and_urls() {
        assert!(is_url("https://example.com"));
        assert!(is_url("mailto:a@b.c"));
        assert!(!is_url("C:\\Users\\x.txt"));
        assert!(!is_url("notes.txt"));
        let here = std::env::current_dir().unwrap().to_string_lossy().to_string();
        let (open, args) = launch_extras(&json!({ "open": [here, "https://example.com"], "args": ["--new-window"] })).unwrap();
        assert_eq!(open.len(), 2);
        assert_eq!(args, vec!["--new-window"]);
        assert!(launch_extras(&json!({ "open": ["/definitely/not/here.txt"] })).unwrap_err().0.contains("nothing to open"));
        assert!(launch_extras(&json!({ "args": "x" })).is_err());
        assert_eq!(
            windows_command_line(&["a".into(), "b c".into(), "say \"hi\"".into(), "C:\\dir\\".into(), "".into()]),
            "a \"b c\" \"say \\\"hi\\\"\" C:\\dir\\ \"\""
        );
        assert_eq!(windows_command_line(&["C:\\my dir\\".into()]), "\"C:\\my dir\\\\\"");
    }
}
