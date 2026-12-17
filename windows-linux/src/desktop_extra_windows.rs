//! Windows halves of quit_app and set_window (see desktop_extra.rs).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, PostMessageW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_MAXIMIZE,
    SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE,
};
use windows::core::BOOL;

use super::{WindowChange, WindowRow, WindowState, still_running, window_now};
use crate::platform::{DesktopError, Result};

fn hwnd(id: u64) -> HWND {
    HWND(id as usize as *mut _)
}

/// The visible top-level windows of a process.
fn top_level_windows(pid: u32) -> Vec<HWND> {
    struct Search {
        pid: u32,
        found: Vec<HWND>,
    }
    unsafe extern "system" fn visit(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: `param` is the `&mut Search` passed to EnumWindows below,
        // which outlives the enumeration.
        let search = unsafe { &mut *(param.0 as *mut Search) };
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        if owner == search.pid && unsafe { IsWindowVisible(window) }.as_bool() {
            search.found.push(window);
        }
        BOOL(1)
    }
    let mut search = Search { pid, found: Vec::new() };
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize)) };
    search.found
}

fn title(window: HWND) -> String {
    let mut buffer = [0u16; 512];
    let len = unsafe { GetWindowTextW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

/// Ask every top-level window of the process to close, as its close button
/// would. Returns how many were asked.
pub fn request_quit(pid: u32) -> Result<usize> {
    let windows = top_level_windows(pid);
    for window in &windows {
        let _ = unsafe { PostMessageW(Some(*window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    Ok(windows.len())
}

/// Whether the process has exited within `wait`. A process that cannot be
/// opened any more is gone.
pub fn wait_exit(pid: u32, wait: Duration) -> bool {
    let Ok(process) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        return true;
    };
    let ended = unsafe { WaitForSingleObject(process, wait.as_millis() as u32) } == WAIT_OBJECT_0;
    let _ = unsafe { CloseHandle(process) };
    ended
}

pub fn kill(pid: u32) -> Result<()> {
    let process = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) }
        .map_err(|error| DesktopError::new(format!("could not open pid {pid} to end it: {error}")))?;
    let ended = unsafe { TerminateProcess(process, 1) };
    let _ = unsafe { CloseHandle(process) };
    ended.map_err(|error| DesktopError::new(format!("could not end pid {pid}: {error}")))
}

/// A Store app (Calculator, Settings, Photos) lives in a frame window that
/// ApplicationFrameHost owns, and that one process frames every Store app:
/// close the frame windows titled like the app, the way their close button
/// does, and never end the host.
pub fn close_hosted(pid: u32, label: &str, title_hint: Option<&str>, force: bool) -> Result<String> {
    if force {
        return Err(DesktopError::new(format!(
            "{label} is a Store app framed by ApplicationFrameHost, which frames every other Store app too, so it \
             cannot be ended by force — answer its dialog, or close the window with set_window state close"
        )));
    }
    let Some(hint) = title_hint.map(str::trim).filter(|hint| !hint.is_empty() && hint.parse::<u32>().is_err()) else {
        return Err(DesktopError::new(format!(
            "pid {pid} is ApplicationFrameHost, which frames every Store app's window — pass the app's name \
             (such as \"Calculator\") instead of the pid, or close one window with list_windows and set_window"
        )));
    };
    let wanted = hint.to_lowercase();
    let windows: Vec<HWND> =
        top_level_windows(pid).into_iter().filter(|window| title(*window).to_lowercase().contains(&wanted)).collect();
    if windows.is_empty() {
        return Err(DesktopError::new(format!("no window titled like \"{hint}\" is open — call list_windows")));
    }
    for window in &windows {
        let _ = unsafe { PostMessageW(Some(*window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if windows.iter().all(|window| !unsafe { IsWindow(Some(*window)) }.as_bool()) {
            return Ok(format!("quit {label}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(still_running(label))
}

fn frame(window: HWND) -> (i32, i32, i32, i32) {
    let mut rect = RECT::default();
    let _ = unsafe { GetWindowRect(window, &mut rect) };
    (rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top)
}

/// set_window on Windows. Moves and restores use SWP_NOACTIVATE and
/// SW_SHOWNOACTIVATE; maximizing has no such flag, so the window the user had
/// in front is given the foreground back afterwards.
pub fn set_window(id: u64, row: &WindowRow, change: &WindowChange) -> Result<String> {
    let window = hwnd(id);
    if !unsafe { IsWindow(Some(window)) }.as_bool() {
        return Err(DesktopError::new(format!("no open window w{id} — call list_windows for current ids")));
    }
    match change.state {
        Some(WindowState::Close) => {
            let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if !unsafe { IsWindow(Some(window)) }.as_bool() {
                    return Ok(format!("closed w{id} ({} \"{}\")", row.app, row.title));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            return Ok(format!(
                "asked w{id} ({} \"{}\") to close; it is still open (it may be asking to save)",
                row.app, row.title
            ));
        }
        Some(WindowState::Minimize) => {
            let _ = unsafe { ShowWindow(window, SW_SHOWMINNOACTIVE) };
        }
        Some(WindowState::Maximize) => {
            let previous = unsafe { GetForegroundWindow() };
            let _ = unsafe { ShowWindow(window, SW_MAXIMIZE) };
            if !previous.0.is_null() && previous != window {
                let _ = unsafe { SetForegroundWindow(previous) };
            }
        }
        Some(WindowState::Normal) => {
            let _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
        }
        None => {}
    }
    if change.moves() {
        // A maximized or minimized window keeps its restored frame apart;
        // moving it means restoring it first.
        if unsafe { IsZoomed(window) }.as_bool() || unsafe { IsIconic(window) }.as_bool() {
            let _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
        }
        let (x, y, width, height) = frame(window);
        let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
        if change.x.is_none() {
            flags |= SWP_NOMOVE;
        }
        if change.width.is_none() && change.height.is_none() {
            flags |= SWP_NOSIZE;
        }
        unsafe {
            SetWindowPos(
                window,
                None,
                change.x.map_or(x, |value| value.round() as i32),
                change.y.map_or(y, |value| value.round() as i32),
                change.width.map_or(width, |value| value.round() as i32),
                change.height.map_or(height, |value| value.round() as i32),
                flags,
            )
        }
        .map_err(|error| DesktopError::new(format!("could not move w{id}: {error}")))?;
    }
    std::thread::sleep(Duration::from_millis(150));
    Ok(window_now(
        id,
        frame(window),
        unsafe { IsIconic(window) }.as_bool(),
        unsafe { IsZoomed(window) }.as_bool(),
    ))
}
