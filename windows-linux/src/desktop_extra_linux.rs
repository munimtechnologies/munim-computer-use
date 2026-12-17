//! Linux (X11) halves of quit_app and set_window (see desktop_extra.rs):
//! EWMH client messages to the window manager, as a pager or a taskbar sends
//! them, so the window manager decides how to carry them out.

use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask};
use x11rb::rust_connection::RustConnection;

use super::{WindowChange, WindowRow, WindowState, window_now};
use crate::platform::{DesktopError, Result};

fn x11_error(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::new(format!("X11 request failed: {error}"))
}

struct X {
    conn: RustConnection,
    root: u32,
}

impl X {
    fn connect() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).map_err(|error| {
            DesktopError::new(format!(
                "no X11 display ({error}) — window changes need X11 or XWayland; native Wayland apps manage their own windows"
            ))
        })?;
        let root = conn.setup().roots[screen].root;
        Ok(Self { conn, root })
    }

    fn atom(&self, name: &str) -> Result<u32> {
        Ok(self.conn.intern_atom(false, name.as_bytes()).map_err(x11_error)?.reply().map_err(x11_error)?.atom)
    }

    /// An EWMH/ICCCM client message about `window`, sent to the root window
    /// where the window manager listens.
    fn message(&self, window: u32, kind: &str, data: [u32; 5]) -> Result<()> {
        let event = ClientMessageEvent::new(32, window, self.atom(kind)?, data);
        self.conn
            .send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, event)
            .map_err(x11_error)?;
        self.conn.flush().map_err(x11_error)
    }

    fn states(&self, window: u32) -> Vec<u32> {
        let Ok(net_wm_state) = self.atom("_NET_WM_STATE") else { return Vec::new() };
        self.conn
            .get_property(false, window, net_wm_state, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().map(|values| values.collect()))
            .unwrap_or_default()
    }

    fn exists(&self, window: u32) -> bool {
        self.conn.get_geometry(window).ok().and_then(|cookie| cookie.reply().ok()).is_some()
    }

    /// Frame in root coordinates, and whether it is minimized and maximized.
    fn read_back(&self, window: u32) -> Result<((i32, i32, i32, i32), bool, bool)> {
        let geometry = self.conn.get_geometry(window).map_err(x11_error)?.reply().map_err(x11_error)?;
        let origin = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        let states = self.states(window);
        let hidden = self.atom("_NET_WM_STATE_HIDDEN")?;
        let vertical = self.atom("_NET_WM_STATE_MAXIMIZED_VERT")?;
        let horizontal = self.atom("_NET_WM_STATE_MAXIMIZED_HORZ")?;
        Ok((
            (i32::from(origin.dst_x), i32::from(origin.dst_y), i32::from(geometry.width), i32::from(geometry.height)),
            states.contains(&hidden),
            states.contains(&vertical) && states.contains(&horizontal),
        ))
    }
}

/// Ask every window of the process to close (`_NET_CLOSE_WINDOW`, as a
/// taskbar's close does), or send SIGTERM when it has none.
pub fn request_quit(pid: u32) -> Result<usize> {
    let windows: Vec<u64> =
        super::window_rows().unwrap_or_default().into_iter().filter(|row| row.pid == pid).map(|row| row.id).collect();
    if windows.is_empty() {
        // SAFETY: plain kill(2) with a pid we resolved; no memory involved.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        return Ok(0);
    }
    let x = X::connect()?;
    for window in &windows {
        x.message(*window as u32, "_NET_CLOSE_WINDOW", [0, 2, 0, 0, 0])?;
    }
    Ok(windows.len())
}

/// Whether the process has exited (or is a zombie waiting for its parent).
pub fn wait_exit(pid: u32, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let alive = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rfind(')').map(|close| stat[close + 1..].trim_start().starts_with('Z')).map(|zombie| !zombie))
            .unwrap_or(false);
        if !alive {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn kill(pid: u32) -> Result<()> {
    // SAFETY: plain kill(2) with a pid we resolved; no memory involved.
    if unsafe { libc::kill(pid as i32, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(DesktopError::new(format!("could not end pid {pid}: {}", std::io::Error::last_os_error())))
    }
}

/// Store-app frames exist only on Windows.
pub fn close_hosted(_pid: u32, label: &str, _title_hint: Option<&str>, _force: bool) -> Result<String> {
    Err(DesktopError::new(format!("cannot quit {label} here")))
}

pub fn set_window(id: u64, row: &WindowRow, change: &WindowChange) -> Result<String> {
    let window = u32::try_from(id).map_err(|_| DesktopError::new(format!("w{id} is not an X11 window id")))?;
    let x = X::connect()?;
    if !x.exists(window) {
        return Err(DesktopError::new(format!("no open window w{id} — call list_windows for current ids")));
    }
    let vertical = x.atom("_NET_WM_STATE_MAXIMIZED_VERT")?;
    let horizontal = x.atom("_NET_WM_STATE_MAXIMIZED_HORZ")?;
    match change.state {
        Some(WindowState::Close) => {
            x.message(window, "_NET_CLOSE_WINDOW", [0, 2, 0, 0, 0])?;
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if !x.exists(window) {
                    return Ok(format!("closed w{id} ({} \"{}\")", row.app, row.title));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            return Ok(format!(
                "asked w{id} ({} \"{}\") to close; it is still open (it may be asking to save)",
                row.app, row.title
            ));
        }
        // ICCCM: WM_CHANGE_STATE with IconicState asks the manager to iconify.
        Some(WindowState::Minimize) => x.message(window, "WM_CHANGE_STATE", [3, 0, 0, 0, 0])?,
        // _NET_WM_STATE: 1 adds, 0 removes; 2 = a pager or taskbar asked.
        Some(WindowState::Maximize) => x.message(window, "_NET_WM_STATE", [1, vertical, horizontal, 2, 0])?,
        Some(WindowState::Normal) => {
            x.message(window, "_NET_WM_STATE", [0, vertical, horizontal, 2, 0])?;
            // Mapping an iconified window brings it back (ICCCM).
            if row.minimized {
                x.conn.map_window(window).map_err(x11_error)?;
                x.conn.flush().map_err(x11_error)?;
            }
        }
        None => {}
    }
    if change.moves() {
        if x.states(window).contains(&vertical) {
            x.message(window, "_NET_WM_STATE", [0, vertical, horizontal, 2, 0])?;
        }
        let mut aux = ConfigureWindowAux::new();
        if let (Some(left), Some(top)) = (change.x, change.y) {
            aux = aux.x(left.round() as i32).y(top.round() as i32);
        }
        if let Some(width) = change.width {
            aux = aux.width(width.round().max(1.0) as u32);
        }
        if let Some(height) = change.height {
            aux = aux.height(height.round().max(1.0) as u32);
        }
        x.conn.configure_window(window, &aux).map_err(x11_error)?;
        x.conn.flush().map_err(x11_error)?;
    }
    std::thread::sleep(Duration::from_millis(200));
    let (frame, minimized, maximized) = x.read_back(window)?;
    Ok(window_now(id, frame, minimized, maximized))
}
