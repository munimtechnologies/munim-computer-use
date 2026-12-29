//! Windows backend, built on UI Automation.
//!
//! UI Automation is the direct counterpart to the macOS Accessibility API: the
//! same tree of roles, names and values, and the same patterns (Invoke, Value,
//! Text) that let us press a button properly instead of guessing at pixels.
//! Coordinates remain available as a fallback for canvas-style UIs that expose
//! nothing useful.

use std::collections::{HashMap, HashSet};

use uiautomation::UIAutomation;
use uiautomation::UIElement;
use uiautomation::core::{UICacheRequest, UICondition};
use uiautomation::inputs::{Mouse, MouseButton};
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UIRangeValuePattern, UIScrollItemPattern, UIScrollPattern,
    UISelectionItemPattern, UITextPattern, UITogglePattern, UIValuePattern,
};
use uiautomation::types::{ControlType, Handle, Point as UIPoint, ScrollAmount, TreeScope, UIProperty};
use uiautomation::variants::Variant;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::{
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MonitorFromPoint, MonitorFromWindow, ScreenToClient,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    IsWindowEnabled, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    GetKeyboardState, MOUSEINPUT, MapVirtualKeyW, SendInput, SetKeyboardState, VIRTUAL_KEY, VkKeyScanW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_CLICK, ChildWindowFromPointEx, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, EnumChildWindows, EnumWindows, GW_OWNER, GetClassNameW,
    GA_ROOT, GA_ROOTOWNER, GetAncestor, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow,
    IsWindowVisible,
    GetCursorPos, GetForegroundWindow, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, SMTO_ABORTIFHUNG, SMTO_NORMAL, SW_RESTORE,
    SendMessageTimeoutW, WM_NULL,
    SetForegroundWindow, ShowWindow, WindowFromPoint, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, GWL_STYLE,
    GWL_EXSTYLE, GW_HWNDNEXT,
    WS_EX_LAYERED, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};

use super::agent_cursor::AgentCursor;
use super::outline::{self, Bounds, Fingerprint, Listed, OcrMode, OcrText, truncate};
use super::typed;
use super::{Button, Desktop, DesktopError, ElementAction, InputAt, Mods, Point, Result, ScrollDirection, StateOptions, format_app_list};
use crate::desktop_extra::{count_suffix, describe_extras, menu_matches, menu_missing, menu_trail, unsupported_action};
use crate::apps;
use crate::identity;
use crate::keys::{self, Key, Named};

/// One wheel notch, as Windows defines it.
const WHEEL_DELTA: i32 = 120;

/// What an id from the latest `get_app_state` stands for.
enum Entry {
    /// An accessibility element, with what it was when listed and the
    /// top-level window it lives in.
    Element { element: UIElement, fingerprint: Fingerprint, window: HWND },
    /// A line of on-screen text OCR found in `window`, acted on at its centre.
    Ocr { center: (f64, f64), window: HWND },
}

/// A registry entry that passed the freshness check.
enum Target {
    Element { element: UIElement, window: HWND, minimized: bool },
    Ocr { x: f64, y: f64, window: HWND },
}

pub struct WindowsDesktop {
    automation: UIAutomation,
    /// Entries from the most recent `get_app_state`, keyed by the numeric
    /// part of the `e12` ids handed to the model.
    registry: HashMap<u32, Entry>,
    /// The app they belong to (`Desktop::snapshot_app`).
    snapshot_app: Option<(u32, String)>,
    /// Fetches a parent's children with every property the walk reads in one
    /// cross-process call, instead of a round trip per property per element.
    /// `None` if the request could not be built; the walk then reads live.
    batch: Option<Batch>,
    /// Top-level window of the last click or focus, as a raw handle. Clicks are
    /// delivered in the background and leave the user's window in front, so
    /// keystrokes that follow are steered here instead of to the foreground.
    input_window: Option<isize>,
}

/// The foreground, lent to the agent's window by `borrow_foreground`.
struct Lent {
    previous: HWND,
    /// Dropped once the foreground is back, which replays the user's keys.
    _held: Option<super::user_keys::Hold>,
}

struct Batch {
    request: UICacheRequest,
    all: UICondition,
    /// Children of a scroll container minus the rows UIA reports scrolled
    /// away, so a long list costs its visible rows rather than all of them.
    without_hidden_rows: UICondition,
    /// Just those hidden rows, to count them without fetching their properties.
    hidden_rows: UICondition,
    /// A window's whole tree, in the same control view `request` walks, with
    /// the same properties, in one round trip. Walking it a level per request
    /// cost one cross-process call per element with children: about 200 calls
    /// for a File Explorer window. What is off screen is still left out by
    /// the walk, by the same rules; it is just already fetched.
    tree: UICacheRequest,
}

/// The properties `Node::cached` reads.
const BATCHED: [UIProperty; 10] = [
    UIProperty::ControlType,
    UIProperty::Name,
    UIProperty::IsEnabled,
    UIProperty::IsOffscreen,
    UIProperty::BoundingRectangle,
    UIProperty::ValueValue,
    UIProperty::IsScrollPatternAvailable,
    UIProperty::IsWindowPatternAvailable,
    UIProperty::WindowIsModal,
    UIProperty::IsDialog,
];

impl WindowsDesktop {
    pub fn new() -> Result<Self> {
        let automation = Self::automation().map_err(|error| {
            DesktopError::new(format!("failed to initialise UI Automation: {error}"))
        })?;
        let batch = Self::batch_request(&automation);
        Ok(Self {
            automation,
            registry: HashMap::new(),
            snapshot_app: None,
            batch,
            input_window: None,
        })
    }

    /// The UI Automation client. The crate makes the Windows 7 `CUIAutomation`;
    /// `CUIAutomation8` (Windows 8 and later) hands over a window's whole tree
    /// about a fifth faster: a File Explorer window's 264 elements in 98 ms
    /// instead of 122 ms, and that one request is nearly all of get_app_state.
    /// Its defaults match the old client's (focus is still set before a
    /// pattern call; same connection and transaction timeouts), so acting is
    /// unchanged. The crate's client stays as the fallback.
    fn automation() -> uiautomation::Result<UIAutomation> {
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
        use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation};
        // Initialises COM for this thread (multithreaded) as before.
        let fallback = UIAutomation::new()?;
        let newer: windows::core::Result<IUIAutomation> =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) };
        Ok(newer.map(UIAutomation::from).unwrap_or(fallback))
    }

    fn property_request(automation: &UIAutomation) -> Option<UICacheRequest> {
        let request = automation.create_cache_request().ok()?;
        for property in BATCHED {
            // IsDialog needs Windows 10 1809; older systems just go without it.
            if request.add_property(property).is_err() && property != UIProperty::IsDialog {
                return None;
            }
        }
        Some(request)
    }

    fn tree_request(automation: &UIAutomation) -> Option<UICacheRequest> {
        let request = Self::property_request(automation)?;
        request.set_tree_scope(TreeScope::Subtree).ok()?;
        Some(request)
    }

    fn batch_request(automation: &UIAutomation) -> Option<Batch> {
        let request = Self::property_request(automation)?;
        // Rows as `Node::is_row` defines them: ListItem, TreeItem, DataItem.
        let row_type = |id: i32| automation.create_property_condition(UIProperty::ControlType, Variant::from(id), None);
        let rows = automation.create_or_condition(
            automation.create_or_condition(row_type(50007).ok()?, row_type(50024).ok()?).ok()?,
            row_type(50029).ok()?,
        ).ok()?;
        let offscreen = || automation.create_property_condition(UIProperty::IsOffscreen, Variant::from(true), None);
        let hidden_rows = automation.create_and_condition(offscreen().ok()?, rows).ok()?;
        let without_hidden_rows = automation.create_not_condition(hidden_rows.clone()).ok()?;
        Some(Batch {
            request,
            tree: Self::tree_request(automation)?,
            all: automation.create_true_condition().ok()?,
            without_hidden_rows,
            hidden_rows,
        })
    }

    /// Resolve an id, rechecking that the element is still what was listed:
    /// acting on whatever now sits at a stale handle is worse than failing.
    fn resolve(&self, id: u32) -> Result<Target> {
        let entry = self.registry.get(&id).ok_or_else(|| {
            DesktopError::new(format!(
                "element e{id} is not in the current snapshot — call get_app_state again, ids are per-snapshot"
            ))
        })?;
        match entry {
            Entry::Ocr { center, window } => Ok(Target::Ocr { x: center.0, y: center.1, window: *window }),
            Entry::Element { element, fingerprint, window } => {
                // A destroyed window's controls can still answer from a
                // proxy's cache, so check the window itself first.
                let mut silent = outline::Silent::default();
                let hung = || outline::silent_error(&format!("e{id}'s window {}", describe_window(*window)));
                if !may_ask(&mut silent, *window) {
                    return Err(hung());
                }
                let current = if unsafe { IsWindow(Some(*window)) }.as_bool() { Self::fingerprint(element) } else { None };
                if current.is_none() {
                    // Gone, or it froze too recently for the check above.
                    silent.suspect(window_thread(*window));
                    if !may_ask(&mut silent, *window) {
                        return Err(hung());
                    }
                }
                outline::check_fresh(id, fingerprint, current.as_ref())?;
                Ok(Target::Element {
                    element: element.clone(),
                    window: *window,
                    minimized: unsafe { IsIconic(*window) }.as_bool(),
                })
            }
        }
    }

    /// The element's role and name as it is now; `None` once it is gone.
    fn fingerprint(element: &UIElement) -> Option<Fingerprint> {
        let role = element.get_control_type().ok()?;
        let name = element.get_name().ok()?;
        Some(Fingerprint { role: format!("{role:?}"), name })
    }

    /// Where a coordinate action aims at a resolved target.
    fn target_point(&self, id: u32, target: &Target) -> Result<(f64, f64)> {
        let (x, y, window) = match target {
            Target::Ocr { x, y, window } => (*x, *y, *window),
            // A minimized window's controls sit far off screen: a click there
            // would land on whatever is actually at those coordinates.
            Target::Element { minimized: true, .. } => return Err(outline::minimized_error(id)),
            Target::Element { element, window, .. } => {
                let (mut x, mut y) = Self::center(element)?;
                // Out of view, or something else in front: let the control
                // scroll itself into view once, then measure again.
                let placed = Self::check_on_screen(id, *window, x, y).and_then(|()| self.check_hit(id, element, x, y));
                if let Err(error) = placed {
                    let scrolled = element
                        .get_pattern::<UIScrollItemPattern>()
                        .and_then(|pattern| pattern.scroll_into_view())
                        .is_ok();
                    if !scrolled {
                        return Err(error);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    (x, y) = Self::center(element)?;
                    Self::check_on_screen(id, *window, x, y)?;
                    self.check_hit(id, element, x, y)?;
                }
                (x, y, *window)
            }
        };
        Self::check_uncovered(id, window, x, y)?;
        Ok((x, y))
    }

    /// What a press at the point would land on, from UI Automation's own hit
    /// test. An element's bounds say where it would be; inside a scrolled
    /// page or list that point can belong to a sticky header, a dialog or
    /// another checkbox, and clicking it there acts on that instead. Accepts
    /// the element, anything inside it, or a small wrapper around it; refuses
    /// anything else. A hit test that does not answer changes nothing.
    fn check_hit(&self, id: u32, element: &UIElement, x: f64, y: f64) -> Result<()> {
        let Ok(hit) = self.automation.element_from_point(UIPoint::new(x.round() as i32, y.round() as i32)) else {
            return Ok(());
        };
        let Ok(walker) = self.automation.get_raw_view_walker() else {
            return Ok(());
        };
        let same = |a: &UIElement, b: &UIElement| self.automation.compare_elements(a, b).unwrap_or(false);
        let mut at = Some(hit.clone());
        for _ in 0..60 {
            let Some(node) = at else { break };
            if same(&node, element) {
                return Ok(());
            }
            at = walker.get_parent(&node).ok();
        }
        let area = |el: &UIElement| {
            el.get_bounding_rectangle()
                .map(|rect| f64::from(rect.get_right() - rect.get_left()) * f64::from(rect.get_bottom() - rect.get_top()))
                .unwrap_or(f64::MAX)
        };
        let mut at = walker.get_parent(element).ok();
        for _ in 0..8 {
            let Some(node) = at else { break };
            if same(&node, &hit) {
                if area(&hit) <= area(element).max(48.0 * 48.0) * 4.0 {
                    return Ok(());
                }
                break;
            }
            at = walker.get_parent(&node).ok();
        }
        let kind = hit.get_localized_control_type().unwrap_or_default();
        let name = hit.get_name().unwrap_or_default();
        let what = match (kind.is_empty(), name.trim().is_empty()) {
            (_, false) => format!("{} \"{}\"", if kind.is_empty() { "an element" } else { kind.as_str() }, name.trim().chars().take(50).collect::<String>()),
            (false, true) => kind,
            (true, true) => "another element".to_string(),
        };
        Err(DesktopError::new(format!(
            "not clicked: e{id} is covered at ({x:.0}, {y:.0}) by {what}, or is scrolled out of view, so nothing was \
             pressed. Scroll it into view or close what is in front, then call get_app_state again"
        )))
    }

    /// A control can be listed with bounds far outside its window: an input
    /// kept off screen on purpose (Google Docs' "Edit document" sits near
    /// y = -9850), or content scrolled away and listed with offscreen. Pointer
    /// input aimed there reaches whatever the clamped cursor lands on, so
    /// refuse instead of reporting a click that never reached the control (#32).
    fn check_on_screen(id: u32, window: HWND, x: f64, y: f64) -> Result<()> {
        let mut rect = RECT::default();
        let in_window = unsafe { GetWindowRect(window, &mut rect) }.is_ok()
            && point_in_rect(x, y, &rect);
        if in_window && on_display(x, y) {
            return Ok(());
        }
        Err(DesktopError::new(format!(
            "e{id} has no on-screen point to click: its centre ({x:.0}, {y:.0}) lies outside its window{}, so \
             nothing was clicked and keyboard focus did not move. It is scrolled out of view or kept off screen \
             on purpose (such as a hidden text input behind a canvas). Scroll it into view and call get_app_state \
             again, click the visible content it belongs to, or reach it through accessibility: type_text or \
             set_value with element_id focus the control itself",
            if on_display(x, y) { "" } else { " and off every display" }
        )))
    }

    /// A coordinate action reaches whatever window is on top at the point:
    /// the real cursor clicks it, and posted messages go to it. When another
    /// app's window covers the target there, refuse rather than act on it,
    /// and say which window that is (#50).
    fn check_uncovered(id: u32, window: HWND, x: f64, y: f64) -> Result<()> {
        let Some(at) = Self::window_at(POINT { x: x.round() as i32, y: y.round() as i32 }) else {
            return Ok(());
        };
        let root = unsafe { GetAncestor(at, GA_ROOT) };
        let top = window_pid(root);
        if top == window_pid(window) || top == std::process::id() {
            return Ok(());
        }
        // A Windows Security prompt (a firewall or credential prompt) lays an
        // invisible layer over the whole screen that takes every click until
        // it is answered, which activating the app cannot get past.
        let class = Self::class_name(root);
        if class.starts_with("Shell_SystemDim") {
            return Err(outline::system_prompt_error(id));
        }
        let ex_style = unsafe { GetWindowLongW(root, GWL_EXSTYLE) } as u32;
        let foreground = unsafe { GetForegroundWindow() };
        let cover = outline::Cover {
            program: crate::bridge_diag::process_exe(window_pid(root))
                .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned())),
            class,
            topmost: ex_style & WS_EX_TOPMOST.0 != 0,
            target_in_front: !foreground.0.is_null() && window_pid(foreground) == window_pid(window),
        };
        Err(outline::covered_error(id, x, y, &cover))
    }

    fn class_name(hwnd: HWND) -> String {
        let mut buf = [0u16; 128];
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        String::from_utf16_lossy(&buf[..len.max(0) as usize])
    }

    /// The window a press at `point` reaches: WindowFromPoint's, looking past
    /// top-level windows that are on top but not there for input. Those are
    /// click-through overlays (another agent's pointer, a recorder's frame)
    /// and windows DWM keeps cloaked (apps on another virtual desktop,
    /// suspended Store apps). Below one, the answer is a top-level window.
    fn window_at(point: POINT) -> Option<HWND> {
        let at = unsafe { WindowFromPoint(point) };
        if at.0.is_null() {
            return None;
        }
        let mut root = unsafe { GetAncestor(at, GA_ROOT) };
        if !Self::passes_input(root) {
            return Some(at);
        }
        for _ in 0..64 {
            root = Self::next_window_at(root, point)?;
            if !Self::passes_input(root) {
                return Some(root);
            }
        }
        None
    }

    /// Whether input at any point of `hwnd` goes through it to the window below.
    fn passes_input(hwnd: HWND) -> bool {
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if ex_style & WS_EX_TRANSPARENT.0 != 0 && ex_style & WS_EX_LAYERED.0 != 0 {
            return true;
        }
        let mut cloaked = 0u32;
        unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        }
        .is_ok()
            && cloaked != 0
    }

    /// The next visible top-level window below `hwnd` in z-order whose frame
    /// holds `point`.
    fn next_window_at(hwnd: HWND, point: POINT) -> Option<HWND> {
        let mut at = hwnd;
        for _ in 0..4096 {
            at = unsafe { GetWindow(at, GW_HWNDNEXT) }.ok()?;
            if at.0.is_null() {
                return None;
            }
            if !unsafe { IsWindowVisible(at) }.as_bool() || unsafe { IsIconic(at) }.as_bool() {
                continue;
            }
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(at, &mut rect) }.is_ok()
                && point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
            {
                return Some(at);
            }
        }
        None
    }

    /// Centre of an element in screen coordinates.
    fn center(element: &UIElement) -> Result<(f64, f64)> {
        let rect = element.get_bounding_rectangle().map_err(|error| {
            DesktopError::new(format!("element has no on-screen bounds: {error}"))
        })?;
        let width = rect.get_right() - rect.get_left();
        let height = rect.get_bottom() - rect.get_top();
        if width <= 0 || height <= 0 {
            return Err(DesktopError::new(
                "element is not visible on screen — scroll it into view first",
            ));
        }
        Ok((
            f64::from(rect.get_left()) + f64::from(width) / 2.0,
            f64::from(rect.get_top()) + f64::from(height) / 2.0,
        ))
    }

    fn point_coordinates(&self, target: Point) -> Result<(f64, f64)> {
        match target {
            Point::Screen(x, y) => {
                check_display_point(x, y)?;
                Ok((x, y))
            }
            Point::Element(id) => self.target_point(id, &self.resolve(id)?),
        }
    }

    /// Press an element through its own patterns rather than a pointer. Invoke
    /// is the control's own click handler. A minimized window cannot take a
    /// pointer click at all, so there Toggle and SelectionItem stand in for
    /// the click on checkboxes, list rows and tabs.
    fn press_through_patterns(id: u32, element: &UIElement, window: HWND, minimized: bool) -> Option<String> {
        let report = |verb: &str, answer: Option<uiautomation::Result<()>>| match answer {
            Some(Ok(())) => Some(format!("{verb} e{id}")),
            Some(Err(_)) => None,
            None => Some(format!("{verb} e{id}{STILL_BUSY}")),
        };
        if let Ok(invoke) = element.get_pattern::<UIInvokePattern>() {
            // Wait for the agent pointer to land before invoking, matching Mac.
            if !minimized && let Ok((x, y)) = Self::center(element) {
                AgentCursor::shared().press(x, y);
            }
            if let Some(done) = report("pressed", Self::invoke(element, window, invoke)) {
                return Some(done);
            }
        }
        if minimized {
            if let Ok(toggle) = element.get_pattern::<UITogglePattern>()
                && let Some(done) = report("toggled", act_on(window, move || toggle.toggle()))
            {
                return Some(done);
            }
            if let Ok(item) = element.get_pattern::<UISelectionItemPattern>()
                && let Some(done) = report("selected", act_on(window, move || item.select()))
            {
                return Some(done);
            }
        }
        None
    }

    /// Invoke `element`, or press it the way a mouse would where Invoke is not
    /// safe; None as for `act_on`.
    fn invoke(element: &UIElement, window: HWND, invoke: UIInvokePattern) -> Option<uiautomation::Result<()>> {
        if Self::press_by_message(element, window) {
            return Some(Ok(()));
        }
        act_on(window, move || invoke.invoke())
    }

    /// Press a Windows Forms control by posting it a click. Its Invoke runs the
    /// Click handler inside the request, and while a dialog that opened is up
    /// the app answers no other request, so the dialog could not be read or
    /// closed either (#144). False when this is not one, or cannot be reached.
    fn press_by_message(element: &UIElement, window: HWND) -> bool {
        let forms = |hwnd: HWND| Self::class_name(hwnd).starts_with("WindowsForms10.");
        if !forms(window) || !element.is_enabled().unwrap_or(false) {
            return false;
        }
        let own: isize = element.get_native_window_handle().map(Into::into).unwrap_or_default();
        let own = HWND(own as *mut _);
        if !own.0.is_null() {
            // Its buttons answer BM_CLICK with PerformClick, in front or not.
            return forms(own)
                && Self::class_name(own).to_ascii_uppercase().contains(".BUTTON.")
                && unsafe { PostMessageW(Some(own), BM_CLICK, WPARAM(0), LPARAM(0)) }.is_ok();
        }
        // A toolbar or menu item has no window of its own: click it where it is,
        // if it is the app's window that shows there.
        if unsafe { IsIconic(window) }.as_bool() || element.is_offscreen().unwrap_or(true) {
            return false;
        }
        let Ok((x, y)) = Self::center(element) else { return false };
        Self::root_at(x, y).is_some_and(|root| forms(root) && window_pid(root) == window_pid(window))
            && Self::background_button(x, y, Button::Left, Mods::default())
    }

    /// The control keystrokes will reach: the focused element, once the
    /// target is in front.
    fn typing_field(&self) -> Option<UIElement> {
        self.automation.get_focused_element().ok()
    }

    /// A password field the agent must not write into (UIA `IsPassword`),
    /// unless the user opted in.
    fn refuses_secure_input(element: &UIElement) -> bool {
        !super::secure_field_input_allowed() && element.is_password().unwrap_or(false)
    }

    /// Top-level visible windows belonging to `pid`.
    pub(crate) fn top_level_windows(pid: u32) -> Vec<HWND> {
        struct Search {
            pid: u32,
            found: Vec<HWND>,
        }

        unsafe extern "system" fn visit(window: HWND, param: LPARAM) -> BOOL {
            // SAFETY: `param` is the `&mut Search` handed to EnumWindows below,
            // which outlives the enumeration.
            let search = unsafe { &mut *(param.0 as *mut Search) };
            if window_pid(window) == search.pid && unsafe { IsWindowVisible(window) }.as_bool() {
                search.found.push(window);
            }
            // Non-zero keeps the enumeration going.
            BOOL(1)
        }

        let mut search = Search {
            pid,
            found: Vec::new(),
        };
        let _ = unsafe {
            EnumWindows(
                Some(visit),
                LPARAM(&mut search as *mut Search as isize),
            )
        };
        search.found
    }

    /// Pack client coordinates into an `lParam` for mouse window messages.
    fn pack_client_lparam(x: i32, y: i32) -> LPARAM {
        let lo = (x as u16) as u32;
        let hi = (y as u16) as u32;
        LPARAM(((hi << 16) | lo) as isize)
    }

    /// Resolve the deepest visible child HWND under a screen point.
    fn hwnd_at_screen(x: i32, y: i32) -> Option<HWND> {
        let point = POINT { x, y };
        let mut hwnd = Self::window_at(point)?;
        // Walk into nested children — a single ChildWindowFromPointEx only
        // returns the immediate child, which misses grandchildren.
        loop {
            let mut client = point;
            if !unsafe { ScreenToClient(hwnd, &mut client) }.as_bool() {
                break;
            }
            let child = unsafe {
                ChildWindowFromPointEx(hwnd, client, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED)
            };
            if child.0.is_null() || child.0 == hwnd.0 {
                break;
            }
            hwnd = child;
        }
        Some(hwnd)
    }

    /// Only post mouse messages to control classes known to honor them.
    /// Everything else (Chromium, Qt, DirectInput, unknown) falls through to
    /// the real cursor path so we never report a false click success.
    fn accepts_posted_mouse(hwnd: HWND) -> bool {
        let class = Self::class_name(hwnd);
        if class == "Static" {
            // Static labels ignore mouse messages unless SS_NOTIFY is set.
            const SS_NOTIFY: i32 = 0x0001_0000;
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
            return style & SS_NOTIFY != 0;
        }
        matches!(
            class.as_str(),
            "Button"
                | "Edit"
                | "ComboBox"
                | "ComboLBox"
                | "ListBox"
                | "SysListView32"
                | "SysTreeView32"
                | "SysTabControl32"
                | "ToolbarWindow32"
                | "msctls_trackbar32"
                | "msctls_updown32"
                | "ScrollBar"
                | "#32770"
        ) || class.starts_with("WindowsForms")
    }

    /// Top-level window under a screen point, unless it is one of ours (the
    /// agent pointer overlay).
    fn root_at(x: f64, y: f64) -> Option<HWND> {
        let at = Self::window_at(POINT { x: x.round() as i32, y: y.round() as i32 })?;
        let root = unsafe { GetAncestor(at, GA_ROOT) };
        (!root.0.is_null() && window_pid(root) != std::process::id()).then_some(root)
    }

    /// Put `window` in front for a keystroke. Returns the loan when the
    /// foreground was taken from another window, and so has to be given back;
    /// the user's keys are held until then. With no known target the keys go
    /// wherever focus already is, as before.
    fn borrow_foreground(&mut self, window: Option<HWND>, previous: HWND) -> Result<Option<Lent>> {
        let Some(window) = window else { return Ok(None) };
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            self.input_window = None;
            return Ok(None);
        }
        if window == previous {
            return Ok(None);
        }
        crate::policy::check_foreground("type into a window that is not in front, which has to be brought forward for the keystrokes")?;
        // Keys reaching the target from here on would be the user's, so hold
        // them until their window is back.
        let mut held = super::user_keys::hold();
        if !bring_forward(window) {
            // The UI Automation fallback can take seconds; do not keep the
            // user's typing back that long.
            drop(held.take());
            if !self.activate(window) {
                return Err(DesktopError::new(
                    "Windows would not bring the target window forward, and typing now would land \
                     in the window the user is working in — call activate_app, then try again",
                ));
            }
            held = super::user_keys::hold();
        }
        // Let the window finish activating so the first keys reach its focused control.
        settle_activation(window, 20);
        Ok(Some(Lent { previous, _held: held }))
    }

    /// `bring_forward`, then UI Automation's focus as a fallback: UIA can
    /// activate a window when the foreground lock refuses this process.
    fn activate(&self, window: HWND) -> bool {
        if bring_forward(window) {
            return true;
        }
        if let Ok(element) = self.automation.element_from_handle(Handle::from(window.0 as isize)) {
            let _ = element.set_focus();
        }
        unsafe { GetForegroundWindow() == window }
    }

    /// Return the foreground to the window the user had, once the keystrokes
    /// have been routed. Input is routed to whichever window is in front when
    /// it is processed, not when it is sent, so callers first wait for their
    /// keys to land: switching back at once could deliver the tail of the burst
    /// to the user's window.
    /// The user's keys held meanwhile are replayed after, into their window.
    fn give_foreground_back(&self, lent: Lent) {
        if !lent.previous.0.is_null() && unsafe { IsWindow(Some(lent.previous)) }.as_bool() {
            if self.activate(lent.previous) {
                // Keys that reach a window before it has handled its
                // activation can be lost or land before its caret is restored;
                // keep holding the user's until it has.
                settle_activation(lent.previous, 80);
            }
        }
    }

    /// Run `act` with `mods` down in the key state of `hwnd`'s thread, and put
    /// that state back after. Controls ask GetKeyState whether Ctrl or Shift
    /// is held (a list box's ctrl-click does), not the message's MK_ bits, and
    /// a thread's key state can only be set from a thread attached to its
    /// input. `act` must deliver synchronously (SendMessage), so the control
    /// reads the state while it is set. None if the thread cannot be attached.
    fn with_thread_mods<T>(hwnd: HWND, mods: Mods, act: impl FnOnce() -> T) -> Option<T> {
        if mods.is_empty() {
            return Some(act());
        }
        let theirs = unsafe { GetWindowThreadProcessId(hwnd, None) };
        let ours = unsafe { GetCurrentThreadId() };
        if theirs == 0 || theirs == ours || !unsafe { AttachThreadInput(ours, theirs, true) }.as_bool() {
            return None;
        }
        let mut saved = [0u8; 256];
        let read = unsafe { GetKeyboardState(&mut saved) }.is_ok();
        let mut held = saved;
        for (on, keys) in [
            (mods.shift, [VK_SHIFT, 0xA0]),
            (mods.ctrl, [VK_CONTROL, 0xA2]),
            (mods.alt, [VK_MENU, 0xA4]),
        ] {
            if on {
                for key in keys {
                    held[key as usize] |= 0x80;
                }
            }
        }
        let set = read && unsafe { SetKeyboardState(&held) }.is_ok();
        let result = set.then(act);
        if set {
            let _ = unsafe { SetKeyboardState(&saved) };
        }
        let _ = unsafe { AttachThreadInput(ours, theirs, false) };
        result
    }

    /// A mouse message delivered now, while a held key state is in place.
    fn send_now(hwnd: HWND, message: u32, wparam: usize, lparam: LPARAM) -> bool {
        unsafe { SendMessageTimeoutW(hwnd, message, WPARAM(wparam), lparam, SMTO_ABORTIFHUNG, 1000, None) }.0 != 0
    }

    /// Deliver a mouse message without the cursor: posted, so a busy app does not
    /// hold the call up, or sent while `with_thread_mods` has a key state in place.
    fn deliver(hwnd: HWND, mods: Mods, message: u32, wparam: usize, lparam: LPARAM) -> bool {
        if mods.is_empty() {
            unsafe { PostMessageW(Some(hwnd), message, WPARAM(wparam), lparam) }.is_ok()
        } else {
            Self::send_now(hwnd, message, wparam, lparam)
        }
    }

    /// Click through window messages so the system cursor does not move, with
    /// modifier keys held (see `with_thread_mods`) and their MK_ bits in the
    /// messages. Only used for known-good Win32 classes; callers fall back to
    /// the cursor path when this returns false.
    fn background_button(x: f64, y: f64, button: Button, mods: Mods) -> bool {
        let mk = mods.mk_bits();
        let sx = x.round() as i32;
        let sy = y.round() as i32;
        let Some(hwnd) = Self::hwnd_at_screen(sx, sy) else {
            return false;
        };
        if !Self::accepts_posted_mouse(hwnd) {
            return false;
        }
        let mut client = POINT { x: sx, y: sy };
        if !unsafe { ScreenToClient(hwnd, &mut client) }.as_bool() {
            return false;
        }
        let client = message_point(hwnd, client);
        let lp = Self::pack_client_lparam(client.x, client.y);
        // MK_LBUTTON = 0x0001, MK_RBUTTON = 0x0002, MK_MBUTTON = 0x0010
        let (down, up, held) = match button {
            Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, 0x0002usize),
            Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, 0x0010usize),
            Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, 0x0001usize),
        };
        Self::with_thread_mods(hwnd, mods, || {
            // Prime hover state; some controls ignore down without a prior move.
            let _ = Self::deliver(hwnd, mods, WM_MOUSEMOVE, mk, lp);
            let down_ok = Self::deliver(hwnd, mods, down, held | mk, lp);
            let up_ok = Self::deliver(hwnd, mods, up, mk, lp);
            down_ok && up_ok
        })
        .unwrap_or(false)
    }

    /// Remote control puts the real cursor exactly where the viewer's pointer
    /// is, at once. uiautomation's `move_to` glides there over 500 ms, which
    /// left every streamed pointer move half a second behind the viewer and
    /// queued the rest behind it; it also normalises absolute coordinates
    /// against the primary screen only, so a second monitor was unreachable.
    /// `SetCursorPos` takes virtual-desktop coordinates and posts the
    /// mouse-move itself, so hover states still follow. Every path that moves
    /// the real cursor uses it for the same reason: `move_to`, `click`,
    /// `right_click` and `drag_to` all clamp to the primary display.
    fn jump_cursor(x: f64, y: f64) -> Result<()> {
        // The last resort after background delivery; the user's policy may
        // keep the agent off their pointer (#55).
        crate::policy::check_foreground("act there with the real pointer, since input sent in the background did not reach it")?;
        Mouse::set_cursor_pos(&UIPoint::new(x.round() as i32, y.round() as i32))
            .map_err(|error| DesktopError::new(format!("could not move cursor: {error}")))
    }

    /// Press or release a mouse button where the cursor already is.
    fn mouse_button(flags: MOUSE_EVENT_FLAGS) -> Result<()> {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 },
            },
        };
        if unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) } == 0 {
            return Err(DesktopError::new(
                "the system rejected the synthetic mouse button — a higher-integrity window may have focus",
            ));
        }
        Ok(())
    }

    /// Hold modifier keys with real input around `act`, releasing them whatever
    /// happens so none is left down.
    fn with_held_mods<T>(mods: Mods, act: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut keys = Vec::new();
        if mods.shift {
            keys.push(VK_SHIFT);
        }
        if mods.ctrl {
            keys.push(VK_CONTROL);
        }
        if mods.alt {
            keys.push(VK_MENU);
        }
        if keys.is_empty() {
            return act();
        }
        let down: Vec<INPUT> = keys.iter().map(|vk| vk_input(*vk, false, false)).collect();
        send_inputs(&down)?;
        let result = act();
        let up: Vec<INPUT> = keys.iter().rev().map(|vk| vk_input(*vk, false, true)).collect();
        let released = send_inputs(&up);
        let value = result?;
        released?;
        Ok(value)
    }

    fn control_condition(&self, control: ControlType) -> Result<UICondition> {
        self.automation
            .create_property_condition(UIProperty::ControlType, Variant::from(control as i32), None)
            .map_err(|error| DesktopError::new(format!("UI Automation refused a query: {error}")))
    }

    /// The menu items directly under `container`; `stepped` as for a walk.
    fn menu_items_under(&self, container: &UIElement, stepped: bool) -> Vec<UIElement> {
        if stepped {
            let items = self.step_children(container).into_iter().filter(|node| node.control_type == "MenuItem");
            return items.map(|node| node.element).collect();
        }
        let Ok(items) = self.control_condition(ControlType::MenuItem) else { return Vec::new() };
        container.find_all(TreeScope::Children, &items).unwrap_or_default()
    }

    /// The menu a menu item opened: the item itself when its entries are its
    /// children (WinForms, WPF), a menu under it, or a menu window the app
    /// opened at the top level (classic Win32 menus), not one already walked.
    fn submenu_of(&self, item: &UIElement, pid: u32, title: &str, seen: &[Vec<i32>], stepped: bool) -> Option<UIElement> {
        let menus = self.control_condition(ControlType::Menu).ok()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        loop {
            if !self.menu_items_under(item, stepped).is_empty() {
                return Some(item.clone());
            }
            let menu = if stepped {
                self.step_children(item).into_iter().find(|node| node.control_type == "Menu").map(|node| node.element)
            } else {
                item.find_first(TreeScope::Children, &menus).ok()
            };
            if let Some(menu) = menu
                && !self.menu_items_under(&menu, stepped).is_empty()
            {
                return Some(menu);
            }
            if let Ok(root) = self.automation.get_root_element() {
                let popups: Vec<UIElement> = root
                    .find_all(TreeScope::Children, &menus)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|popup| popup.get_process_id().ok() == Some(pid))
                    .filter(|popup| popup.get_runtime_id().map_or(true, |id| !seen.contains(&id)))
                    .filter(|popup| !self.menu_items_under(popup, stepped).is_empty())
                    .collect();
                if let Some(named) = popups.iter().find(|popup| popup.get_name().is_ok_and(|name| menu_matches(&name, title))) {
                    return Some(named.clone());
                }
                if let Some(first) = popups.into_iter().next() {
                    return Some(first);
                }
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }

    /// A classic slider, scroll bar or spin control's own window, for stepping
    /// it with arrow keys sent to that window when it exposes no RangeValue
    /// pattern (a WinForms TrackBar does not). Up/down for spinners.
    fn stepper_window(element: &UIElement) -> Option<(HWND, bool)> {
        let control = element.get_control_type().ok()?;
        let vertical = match control {
            ControlType::Slider | ControlType::ScrollBar => false,
            ControlType::Spinner => true,
            _ => return None,
        };
        let window: HWND = element.get_native_window_handle().ok()?.into();
        (!window.0.is_null()).then_some((window, vertical))
    }

    /// The expand/collapse pattern for an element: its own, or, for a header
    /// button inside an expander, the expander's (up to two levels up).
    fn expand_collapse_owner(&self, element: &UIElement) -> Option<UIExpandCollapsePattern> {
        if let Ok(pattern) = element.get_pattern::<UIExpandCollapsePattern>() {
            return Some(pattern);
        }
        element.get_pattern::<UITogglePattern>().ok()?;
        let walker = self.automation.get_control_view_walker().ok()?;
        let mut at = walker.get_parent(element).ok();
        for _ in 0..2 {
            let node = at?;
            if let Ok(pattern) = node.get_pattern::<UIExpandCollapsePattern>() {
                return Some(pattern);
            }
            at = walker.get_parent(&node).ok();
        }
        None
    }

    /// The portable actions an element's patterns support.
    fn supported_actions(element: &UIElement) -> Vec<ElementAction> {
        let mut supported = Vec::new();
        if element.get_pattern::<UIInvokePattern>().is_ok() {
            supported.push(ElementAction::Press);
        }
        if element.get_pattern::<UITogglePattern>().is_ok() {
            supported.push(ElementAction::Toggle);
        }
        if element.get_pattern::<UIExpandCollapsePattern>().is_ok() {
            supported.extend([ElementAction::Expand, ElementAction::Collapse]);
        }
        if element.get_pattern::<UISelectionItemPattern>().is_ok() {
            supported.push(ElementAction::Select);
        }
        if element.get_pattern::<UIRangeValuePattern>().is_ok() || Self::stepper_window(element).is_some() {
            supported.extend([ElementAction::Increment, ElementAction::Decrement]);
        }
        if element.get_pattern::<UIScrollItemPattern>().is_ok() {
            supported.push(ElementAction::ScrollIntoView);
        }
        supported.push(ElementAction::Raise);
        supported
    }

    /// Drag with the real cursor: press at `from`, move there in steps, release
    /// at `to`. The button is always released, even if a move fails, so it is
    /// never left held down.
    fn cursor_drag(from: (f64, f64), to: (f64, f64)) -> Result<()> {
        Self::jump_cursor(from.0, from.1)?;
        Self::mouse_button(MOUSEEVENTF_LEFTDOWN)?;
        let steps = 12;
        let mut moved = Ok(());
        for step in 1..=steps {
            std::thread::sleep(std::time::Duration::from_millis(10));
            let t = f64::from(step) / f64::from(steps);
            moved = Self::jump_cursor(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            if moved.is_err() {
                break;
            }
        }
        let released = Self::mouse_button(MOUSEEVENTF_LEFTUP);
        moved.and(released)
    }

    /// Hover counterpart of `background_button`: prime the window under the point
    /// with a mouse-move so it paints hover state, without touching the cursor.
    fn background_hover(x: f64, y: f64) -> bool {
        let sx = x.round() as i32;
        let sy = y.round() as i32;
        let Some(hwnd) = Self::hwnd_at_screen(sx, sy) else {
            return false;
        };
        if !Self::accepts_posted_mouse(hwnd) {
            return false;
        }
        let mut client = POINT { x: sx, y: sy };
        if !unsafe { ScreenToClient(hwnd, &mut client) }.as_bool() {
            return false;
        }
        let client = message_point(hwnd, client);
        let lp = Self::pack_client_lparam(client.x, client.y);
        unsafe { PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), lp) }.is_ok()
    }

    /// Drag inside one classic Win32 control with posted messages, so the
    /// user's cursor stays put. Both ends must land in the same window.
    /// Modifier keys are held as in `background_button`.
    fn background_drag_with(from: (f64, f64), to: (f64, f64), mods: Mods) -> bool {
        let mk = mods.mk_bits();
        let start = (from.0.round() as i32, from.1.round() as i32);
        let end = (to.0.round() as i32, to.1.round() as i32);
        let Some(hwnd) = Self::hwnd_at_screen(start.0, start.1) else {
            return false;
        };
        if !Self::accepts_posted_mouse(hwnd)
            || Self::hwnd_at_screen(end.0, end.1).map(|other| other.0) != Some(hwnd.0)
        {
            return false;
        }
        let client = |x: i32, y: i32| {
            let mut point = POINT { x, y };
            unsafe { ScreenToClient(hwnd, &mut point) }.as_bool().then(|| {
                let point = message_point(hwnd, point);
                Self::pack_client_lparam(point.x, point.y)
            })
        };
        let (Some(down_at), Some(up_at)) = (client(start.0, start.1), client(end.0, end.1)) else {
            return false;
        };
        const MK_LBUTTON: usize = 0x0001;
        Self::with_thread_mods(hwnd, mods, || {
            let deliver = |message, wparam, lparam| Self::deliver(hwnd, mods, message, wparam, lparam);
            let mut delivered = deliver(WM_MOUSEMOVE, mk, down_at) && deliver(WM_LBUTTONDOWN, MK_LBUTTON | mk, down_at);
            let steps = 12;
            for step in 1..=steps {
                let t = f64::from(step) / f64::from(steps);
                let x = start.0 + ((end.0 - start.0) as f64 * t).round() as i32;
                let y = start.1 + ((end.1 - start.1) as f64 * t).round() as i32;
                if let Some(at) = client(x, y) {
                    delivered &= deliver(WM_MOUSEMOVE, MK_LBUTTON | mk, at);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            delivered && deliver(WM_LBUTTONUP, mk, up_at)
        })
        .unwrap_or(false)
    }

    /// Scroll through UI Automation: the nearest ScrollPattern at or above the
    /// element that can move along the requested axis. No input is synthesised.
    fn uia_scroll(&self, element: &UIElement, horizontal: i32, vertical: i32) -> bool {
        let Ok(walker) = self.automation.create_tree_walker() else {
            return false;
        };
        // Wheel deltas are positive for up/right; ScrollPattern increments move
        // down/right, so the vertical sign flips.
        let amount = |delta: i32, invert: bool| match (delta.signum(), invert) {
            (0, _) => ScrollAmount::NoAmount,
            (1, false) | (-1, true) => ScrollAmount::SmallIncrement,
            _ => ScrollAmount::SmallDecrement,
        };
        let (h, v) = (amount(horizontal, false), amount(vertical, true));
        let steps = horizontal.unsigned_abs().max(vertical.unsigned_abs());
        let mut node = Some(element.clone());
        for _ in 0..24 {
            let Some(current) = node else { break };
            if let Ok(pattern) = current.get_pattern::<UIScrollPattern>()
                && pattern.scroll(h, v).is_ok()
            {
                for _ in 1..steps {
                    if pattern.scroll(h, v).is_err() {
                        break;
                    }
                }
                return true;
            }
            node = walker.get_parent(&current).ok();
        }
        false
    }

    /// Send wheel messages to the classic Win32 control under a point, one per
    /// notch, without moving the cursor, with modifier keys held (see
    /// `with_thread_mods`). Wheel messages carry screen coordinates.
    fn post_wheel_with(x: f64, y: f64, horizontal: i32, vertical: i32, mods: Mods) -> bool {
        let mk = mods.mk_bits();
        let (sx, sy) = (x.round() as i32, y.round() as i32);
        let Some(hwnd) = Self::hwnd_at_screen(sx, sy) else {
            return false;
        };
        if !Self::accepts_posted_mouse(hwnd) {
            return false;
        }
        let lparam = Self::pack_client_lparam(sx, sy);
        let (message, delta) = if horizontal != 0 {
            (WM_MOUSEHWHEEL, horizontal)
        } else {
            (WM_MOUSEWHEEL, vertical)
        };
        let notch = (delta.signum() * WHEEL_DELTA) as i16 as u16 as usize;
        Self::with_thread_mods(hwnd, mods, || {
            (0..delta.unsigned_abs()).all(|_| Self::deliver(hwnd, mods, message, (notch << 16) | mk, lparam))
        })
        .unwrap_or(false)
    }

    /// Turn the real wheel by this many notches on each axis.
    fn scroll_wheel(horizontal: i32, vertical: i32) -> Result<()> {
        for (axis, notches) in [(MOUSEEVENTF_HWHEEL, horizontal), (MOUSEEVENTF_WHEEL, vertical)] {
            if notches == 0 {
                continue;
            }
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (notches * WHEEL_DELTA) as u32,
                        dwFlags: axis,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            if sent == 0 {
                return Err(DesktopError::new(
                    "the system rejected synthetic scrolling — another app may be holding an input grab",
                ));
            }
        }
        Ok(())
    }

    /// The children of an element one at a time, up to the first that repeats.
    fn step_children(&self, element: &UIElement) -> Vec<Node> {
        let (Some(batch), Ok(walker)) = (&self.batch, self.automation.get_control_view_walker()) else {
            return Vec::new();
        };
        let mut nodes = Vec::new();
        let mut seen = HashSet::new();
        let mut child = walker.get_first_child_build_cache(element, &batch.request).ok();
        while let Some(current) = child {
            // Without an id there is no telling: stop rather than risk going round.
            if !current.get_runtime_id().is_ok_and(|id| !id.is_empty() && seen.insert(id)) {
                break;
            }
            child = walker.get_next_sibling_build_cache(&current, &batch.request).ok();
            nodes.push(Node::stepped(current));
        }
        nodes
    }

    /// The children of `node`, with their properties: from the cache when
    /// its window's tree was fetched whole, otherwise one request. In that
    /// case, with `skip_hidden_rows`, rows UIA reports scrolled away are left
    /// out on the provider's side and only counted; the second number is that
    /// count.
    fn children(&self, node: &Node, skip_hidden_rows: bool) -> (Vec<Node>, usize) {
        let element = &node.element;
        if node.fetch == Fetch::Stepped {
            return (self.step_children(element), 0);
        }
        if node.fetch == Fetch::InTree {
            // Fetched with the window. Hidden rows are among them, and the
            // walk skips and counts them one by one.
            let found = element.get_cached_children().map(|found| found.into_iter().map(Node::in_tree).collect());
            return (found.unwrap_or_default(), 0);
        }
        if let Some(batch) = &self.batch {
            if skip_hidden_rows
                && let Ok(found) = element.find_all_build_cache(TreeScope::Children, &batch.without_hidden_rows, &batch.request)
            {
                // Counting needs no properties, which is what makes it cheap:
                // 3,000 ListBox rows count in about a fifth of the time it
                // takes to fetch them.
                let hidden = element.find_all(TreeScope::Children, &batch.hidden_rows).map_or(0, |rows| rows.len());
                return (found.into_iter().map(Node::cached).collect(), hidden);
            }
            // A provider that cannot answer FindAll has no children to offer
            // a walker either.
            let found = element
                .find_all_build_cache(TreeScope::Children, &batch.all, &batch.request)
                .map(|found| found.into_iter().map(Node::cached).collect())
                .unwrap_or_default();
            return (found, 0);
        }
        let Ok(walker) = self.automation.create_tree_walker() else {
            return (Vec::new(), 0);
        };
        let mut nodes = Vec::new();
        let mut seen = HashSet::new();
        let mut child = walker.get_first_child(element).ok();
        while let Some(current) = child {
            if current.get_runtime_id().is_ok_and(|id| !id.is_empty() && !seen.insert(id)) {
                break;
            }
            child = walker.get_next_sibling(&current).ok();
            nodes.push(Node::live(current));
        }
        (nodes, 0)
    }

    /// A top-level window as the root of a walk, with its whole tree when
    /// the provider can hand it over in one go. A window that does not answer
    /// is noted in `silent`: each request to it takes about 3 s to fail.
    fn window_node(&self, window: HWND, silent: &mut SilentWindows) -> Option<Node> {
        if !silent.may_ask(window) {
            return None;
        }
        let handle = Handle::from(window.0 as isize);
        if let Some(batch) = &self.batch {
            if steps_through(window) {
                return self.automation.element_from_handle_build_cache(handle, &batch.request).ok().map(Node::stepped);
            }
            if let Ok(element) = self.automation.element_from_handle_build_cache(handle, &batch.tree) {
                return Some(Node::in_tree(element));
            }
            // Not yet a reason to give up on an app that is only slow, unless
            // the system calls it hung by now.
            if !silent.may_ask(window) {
                return None;
            }
            if let Ok(element) = self.automation.element_from_handle_build_cache(handle, &batch.request) {
                return Some(Node::cached(element));
            }
            silent.threads.suspect(window_thread(window));
            if !silent.may_ask(window) {
                return None;
            }
        }
        self.automation.element_from_handle(Handle::from(window.0 as isize)).ok().map(Node::live)
    }

    /// Render one element as an outline row, registering it when it is
    /// interactive enough to be worth an id.
    fn describe(&mut self, walk: &mut Walk, node: &Node, depth: usize, window: HWND, chrome: bool) -> Option<String> {
        let control_type = node.control_type.as_str();
        // Rows with nothing to say are noise in an already large tree.
        if node.name.is_empty() && node.value.is_none() && control_type == "Pane" {
            return None;
        }

        let enabled = node.enabled.unwrap_or(false);
        let interactive = enabled
            && matches!(
                control_type,
                "Button"
                    | "CheckBox"
                    | "ComboBox"
                    | "Edit"
                    | "Document"
                    | "Hyperlink"
                    | "ListItem"
                    | "MenuItem"
                    | "RadioButton"
                    | "Slider"
                    | "SplitButton"
                    | "Tab"
                    | "TabItem"
                    | "Text"
                    | "Tree"
                    | "TreeItem"
            );
        if !chrome && is_app_control(control_type, &node.name, enabled) {
            walk.app_control = true;
        }
        if let Some(bounds) = node.bounds {
            walk.listed.push(Listed {
                bounds,
                name: node.name.clone(),
                value: node.value.clone().unwrap_or_default(),
                chrome: control_type == "TitleBar",
            });
        }

        let mut row = "  ".repeat(depth);
        if interactive {
            walk.next_id += 1;
            row.push_str(&format!("[e{}] ", walk.next_id));
            self.registry.insert(
                walk.next_id,
                Entry::Element {
                    element: node.element.clone(),
                    fingerprint: Fingerprint { role: node.control_type.clone(), name: node.name.clone() },
                    window,
                },
            );
        }
        row.push_str(control_type);
        if !node.name.is_empty() {
            row.push_str(&format!(" \"{}\"", truncate(&node.name, 120)));
        }
        if let Some(value) = &node.value {
            row.push_str(&format!(" = \"{}\"", truncate(value, 120)));
        }
        if !node.enabled.unwrap_or(true) {
            row.push_str(" (disabled)");
        }
        Some(row)
    }

    /// Walk one top-level window, or a dialog inside one.
    fn walk_root(&mut self, walk: &mut Walk, root: &Node, window: &WindowInfo) {
        // A minimized window reports every control as off screen, so nothing
        // is left out of one.
        let clip = if window.minimized { None } else { root.bounds.filter(Bounds::has_area) };
        self.walk(walk, root, 0, clip, window, false);
    }

    /// `clip` is the visible part of the window and the scroll containers
    /// around `node`. Children outside it are skipped with their subtrees,
    /// unless `offscreen` asked for everything.
    fn walk(&mut self, walk: &mut Walk, node: &Node, depth: usize, clip: Option<Bounds>, window: &WindowInfo, chrome: bool) {
        let limits = walk.options;
        if depth > limits.max_depth || walk.rows.len() >= limits.max_elements {
            return;
        }
        if let Some(row) = self.describe(walk, node, depth, window.hwnd, chrome) {
            walk.rows.push(row);
        }
        // At max_depth we still describe this node, but skip child enumeration —
        // walking siblings would only waste UIA work with no lines added.
        if depth == limits.max_depth {
            walk.cut_short = true;
            return;
        }

        let chrome = chrome || node.control_type == "TitleBar";
        let clip = if node.floats() {
            node.bounds.filter(Bounds::has_area)
        } else if node.scrolls {
            outline::narrow_clip(clip, node.bounds)
        } else {
            clip
        };
        let prune = !limits.offscreen && !window.minimized;
        // Long lists live in scroll containers. Without the whole tree in
        // hand, leave their hidden rows to the provider rather than fetching
        // every one.
        let (children, hidden_rows) = self.children(node, prune && node.scrolls);
        walk.skipped += hidden_rows;
        for child in children {
            if walk.rows.len() >= limits.max_elements {
                walk.rows.push(format!(
                    "{}… truncated at {} elements — raise max_elements or target a child",
                    "  ".repeat(depth + 1),
                    limits.max_elements
                ));
                return;
            }
            if prune && outline::is_off_screen(child.bounds, clip, child.offscreen, child.floats(), child.is_row()) {
                walk.skipped += 1;
                continue;
            }
            if walk.find_dialogs && child.dialog {
                walk.dialogs.push((window.clone(), child.element.clone()));
            }
            self.walk(walk, &child, depth + 1, clip, window, chrome);
        }
    }

    /// Top-level dialogs that disable the window that owns them, the way a
    /// modal dialog does: its owner is one of the app's windows and no longer
    /// takes input.
    fn blocking_dialogs(windows: &[HWND]) -> Vec<HWND> {
        windows
            .iter()
            .copied()
            .filter(|window| {
                let Ok(owner) = (unsafe { GetWindow(*window, GW_OWNER) }) else {
                    return false;
                };
                !owner.0.is_null()
                    && windows.iter().any(|other| other.0 == owner.0)
                    && !unsafe { IsWindowEnabled(owner) }.as_bool()
            })
            .collect()
    }

    /// Whether a dialog found during the walk still blocks its window when
    /// read again live: it still exists, is still a modal dialog, and is on
    /// screen inside the window. UIA trees (Chrome's above all, right after a
    /// tab switch) can hand back a dialog that is already gone or hidden; that
    /// one must not scope the read to nothing (#44).
    fn dialog_still_blocks(window: HWND, dialog: &UIElement) -> bool {
        let live = Node::live(dialog.clone());
        if !live.dialog || live.offscreen {
            return false;
        }
        let Some(bounds) = live.bounds.filter(Bounds::has_area) else {
            return false;
        };
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(window, &mut rect) }.is_err() {
            return true;
        }
        let frame = Bounds::from_edges(
            f64::from(rect.left),
            f64::from(rect.top),
            f64::from(rect.right),
            f64::from(rect.bottom),
        );
        bounds.overlaps(&frame)
    }

    /// Run OCR on one of `pid`'s windows (the largest when `window` is None).
    fn read_text(pid: u32, window: Option<HWND>) -> std::result::Result<Vec<OcrText>, String> {
        let wanted = window.map(|window| window.0 as usize as u32);
        let (image, frame) = crate::capture::capture_window_image(pid, wanted).map_err(|error| error.0)?;
        super::ocr::recognize(&image, &frame)
    }
}

/// One element's properties, read in a batch (`cached`) or one by one (`live`).
struct Node {
    element: UIElement,
    control_type: String,
    name: String,
    value: Option<String>,
    enabled: Option<bool>,
    /// UIA's IsOffscreen: scrolled out of view or collapsed away.
    offscreen: bool,
    bounds: Option<Bounds>,
    /// Has a ScrollPattern, so it clips its children to its own bounds.
    scrolls: bool,
    /// A modal window or dialog: blocks the window it is in.
    dialog: bool,
    fetch: Fetch,
}

/// How to get at a node's children.
#[derive(Clone, Copy, PartialEq)]
enum Fetch {
    /// It came with its window's whole tree: they are in the cache.
    InTree,
    /// One request for all of them.
    AtOnce,
    /// One at a time (see `steps_through`).
    Stepped,
}

/// Whether an element inside a window blocks the rest of it. A modal window
/// does. So does an element that calls itself a dialog, unless its
/// WindowPattern says it is not modal: Chrome exposes every web
/// `role="dialog"` that way, and a cookie banner or a toast that is a
/// non-modal dialog blocks nothing, so it must not hide the page (#44).
fn is_blocking_dialog(control_type: &str, window_pattern: bool, modal: bool, is_dialog: bool) -> bool {
    if window_pattern {
        modal && (control_type == "Window" || is_dialog)
    } else {
        is_dialog
    }
}

fn variant_bool(value: uiautomation::Result<Variant>) -> bool {
    value.ok().and_then(|value| TryInto::<bool>::try_into(value).ok()).unwrap_or(false)
}

fn bounds_of(rect: uiautomation::Result<uiautomation::types::Rect>) -> Option<Bounds> {
    rect.ok().map(|rect| {
        Bounds::from_edges(
            f64::from(rect.get_left()),
            f64::from(rect.get_top()),
            f64::from(rect.get_right()),
            f64::from(rect.get_bottom()),
        )
    })
}

impl Node {
    fn cached(element: UIElement) -> Self {
        let control_type = element
            .get_cached_control_type()
            .map(|kind| format!("{kind:?}"))
            .unwrap_or_else(|_| "Unknown".to_string());
        let dialog = is_blocking_dialog(
            &control_type,
            variant_bool(element.get_cached_property_value(UIProperty::IsWindowPatternAvailable)),
            variant_bool(element.get_cached_property_value(UIProperty::WindowIsModal)),
            variant_bool(element.get_cached_property_value(UIProperty::IsDialog)),
        );
        Self {
            name: element.get_cached_name().unwrap_or_default(),
            value: element
                .get_cached_property_value(UIProperty::ValueValue)
                .ok()
                .and_then(|value| TryInto::<String>::try_into(value).ok())
                .filter(|value| !value.is_empty()),
            enabled: element.is_cached_enabled().ok(),
            offscreen: element.is_cached_offscreen().unwrap_or(false),
            bounds: bounds_of(element.get_cached_bounding_rectangle()),
            scrolls: variant_bool(element.get_cached_property_value(UIProperty::IsScrollPatternAvailable)),
            dialog,
            fetch: Fetch::AtOnce,
            control_type,
            element,
        }
    }

    fn in_tree(element: UIElement) -> Self {
        Self { fetch: Fetch::InTree, ..Self::cached(element) }
    }

    fn stepped(element: UIElement) -> Self {
        Self { fetch: Fetch::Stepped, ..Self::cached(element) }
    }

    fn live(element: UIElement) -> Self {
        let control_type = element
            .get_control_type()
            .map(|kind| format!("{kind:?}"))
            .unwrap_or_else(|_| "Unknown".to_string());
        let dialog = is_blocking_dialog(
            &control_type,
            variant_bool(element.get_property_value(UIProperty::IsWindowPatternAvailable)),
            variant_bool(element.get_property_value(UIProperty::WindowIsModal)),
            element.is_dialog().unwrap_or(false),
        );
        Self {
            name: element.get_name().unwrap_or_default(),
            value: element
                .get_pattern::<UIValuePattern>()
                .ok()
                .and_then(|pattern| pattern.get_value().ok())
                .filter(|value| !value.is_empty()),
            enabled: element.is_enabled().ok(),
            offscreen: element.is_offscreen().unwrap_or(false),
            bounds: bounds_of(element.get_bounding_rectangle()),
            scrolls: variant_bool(element.get_property_value(UIProperty::IsScrollPatternAvailable)),
            dialog,
            fetch: Fetch::AtOnce,
            control_type,
            element,
        }
    }

    fn is_row(&self) -> bool {
        matches!(self.control_type.as_str(), "ListItem" | "TreeItem" | "DataItem")
    }

    /// Menus, tooltips, popups and dialogs float outside their parents, so
    /// they are never skipped as off screen and start a clip of their own.
    fn floats(&self) -> bool {
        self.dialog || matches!(self.control_type.as_str(), "Menu" | "ToolTip" | "Window")
    }
}

#[cfg(test)]
mod dialog_tests {
    use super::is_blocking_dialog;

    #[test]
    fn a_dialog_that_says_it_is_not_modal_blocks_nothing() {
        // Chrome: <dialog> opened with showModal(), or role=dialog aria-modal=true.
        assert!(is_blocking_dialog("Window", true, true, true));
        // Chrome: role=dialog without aria-modal (a cookie banner) — #44.
        assert!(!is_blocking_dialog("Window", true, false, true));
        // A modal window that does not set IsDialog still blocks.
        assert!(is_blocking_dialog("Window", true, true, false));
        // A provider without WindowPattern: IsDialog is all there is to go on.
        assert!(is_blocking_dialog("Pane", false, false, true));
        assert!(!is_blocking_dialog("Pane", false, false, false));
    }
}

/// Added to what a press did when the app has not returned from it.
const STILL_BUSY: &str = " — the app is still handling it, as it is while a dialog this opened is up; call get_app_state to see";

/// How long an app may take to handle an action before the call answers anyway,
/// and how soon it may answer once a dialog is seen.
const ACTION_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);
const DIALOG_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// Runs a UI Automation call that makes an app do something. None when the app
/// has not returned from it: such a call lasts as long as the app's handler,
/// and one that opens a modal dialog returns only when that is closed, which
/// takes the agent, whose next call would never be read (#144).
fn act_on<T: 'static>(window: HWND, call: impl FnOnce() -> T + 'static) -> Option<T> {
    let pid = window_pid(window);
    let before = WindowsDesktop::top_level_windows(pid);
    // A dialog is a new window, and a modal one disables the window it is over.
    let disabled = || !unsafe { IsWindowEnabled(window) }.as_bool();
    let was_disabled = disabled();
    let dialog = || {
        !was_disabled && disabled() || WindowsDesktop::top_level_windows(pid).iter().any(|now| !before.contains(now))
    };
    in_time(ACTION_LIMIT, dialog, call)
}

/// Runs `call` on its own thread, and gives up waiting for it after `limit`, or
/// after a moment once `dialog` is true. The thread ends when the call does.
pub(crate) fn in_time<T: 'static>(limit: std::time::Duration, dialog: impl Fn() -> bool, call: impl FnOnce() -> T + 'static) -> Option<T> {
    use std::sync::mpsc::RecvTimeoutError;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    /// UI Automation's client objects live in the multithreaded apartment,
    /// which this thread joins, so using them there is allowed.
    struct Carried<T>(T);
    unsafe impl<T> Send for Carried<T> {}
    impl<T> Carried<T> {
        fn take(self) -> T {
            self.0
        }
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let call = Carried(call);
    std::thread::spawn(move || {
        let joined = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let _ = sender.send(Carried(call.take()()));
        if joined {
            unsafe { CoUninitialize() };
        }
    });
    let started = std::time::Instant::now();
    loop {
        match receiver.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok(answer) => return Some(answer.take()),
            // The call panicked; as good as no answer.
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {
                let waited = started.elapsed();
                if waited >= limit || waited >= DIALOG_GRACE && dialog() {
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod action_tests {
    use super::{DIALOG_GRACE, in_time};
    use std::time::{Duration, Instant};

    #[test]
    fn an_action_that_returns_is_waited_for() {
        assert_eq!(in_time(Duration::from_secs(5), || false, || 7), Some(7));
        let slow = || {
            std::thread::sleep(Duration::from_millis(400));
            "done"
        };
        assert_eq!(in_time(Duration::from_secs(5), || false, slow), Some("done"), "a slow handler is not cut off");
    }

    #[test]
    fn an_action_held_up_by_a_dialog_does_not_hold_up_the_server() {
        let held = || std::thread::sleep(Duration::from_secs(4));
        let start = Instant::now();
        assert_eq!(in_time(Duration::from_secs(4), || true, held), None);
        assert!(start.elapsed() >= DIALOG_GRACE && start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        let start = Instant::now();
        assert_eq!(in_time(Duration::from_millis(300), || false, held), None, "nor one that shows nothing");
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}

/// Whether a window's elements must be asked for one at a time. In XAML apps a
/// list can hold the same element several times, and then the element's next
/// sibling is itself: the sixteen empty custom colours in Paint's Edit colours
/// dialog are one. A request for a list's children, or for the whole tree, never
/// ends there. The app answers it on its UI thread, so giving up on it does not
/// help: the app stays frozen until it is ended (#144).
fn steps_through(window: HWND) -> bool {
    const XAML: [&str; 5] = [
        "Microsoft.UI.Content.",
        "WinUIDesktopWin32WindowClass",
        "Windows.UI.Composition.DesktopWindowContentBridge",
        "Windows.UI.Core.CoreWindow",
        "ApplicationFrameWindow",
    ];
    unsafe extern "system" fn visit(child: HWND, found: LPARAM) -> BOOL {
        let class = WindowsDesktop::class_name(child);
        let xaml = XAML.iter().any(|prefix| class.starts_with(prefix));
        if xaml {
            // SAFETY: `found` is the `&mut bool` below, which outlives the enumeration.
            unsafe { *(found.0 as *mut bool) = true };
        }
        (!xaml).into()
    }
    let mut found = false;
    let result = LPARAM(&mut found as *mut bool as isize);
    unsafe {
        if visit(window, result).as_bool() {
            let _ = EnumChildWindows(Some(window), Some(visit), result);
        }
    }
    found
}

/// The windows of one read that did not answer.
#[derive(Default)]
struct SilentWindows {
    threads: outline::Silent,
    windows: Vec<HWND>,
}

impl SilentWindows {
    fn may_ask(&mut self, window: HWND) -> bool {
        let ask = may_ask(&mut self.threads, window);
        self.windows.retain(|other| *other != window);
        if !ask {
            self.windows.push(window);
        }
        ask
    }
}

/// Whether the system calls a window hung: no messages handled for 5 s.
pub(crate) fn is_hung(window: u32) -> bool {
    unsafe { IsHungAppWindow(HWND(window as usize as *mut _)) }.as_bool()
}

fn window_thread(window: HWND) -> u32 {
    unsafe { GetWindowThreadProcessId(window, None) }
}

/// `Silent::may_ask` for a window. A thread that is blocked but still answers
/// sent messages can be read, so the probe is one (and does not abort early
/// when the window counts as hung).
fn may_ask(silent: &mut outline::Silent, window: HWND) -> bool {
    let hung = unsafe { IsHungAppWindow(window) }.as_bool();
    silent.may_ask(window_thread(window), hung, || {
        unsafe { SendMessageTimeoutW(window, WM_NULL, WPARAM(0), LPARAM(0), SMTO_NORMAL, 250, None) }.0 != 0
            || !unsafe { IsWindow(Some(window)) }.as_bool()
    })
}

/// The top-level window a walk is in.
#[derive(Clone)]
struct WindowInfo {
    hwnd: HWND,
    index: usize,
    title: String,
    minimized: bool,
}

/// Running totals of one `get_app_state` walk.
struct Walk {
    options: StateOptions,
    next_id: u32,
    rows: Vec<String>,
    /// Subtree roots left out as off screen.
    skipped: usize,
    /// Every listed element with bounds, so OCR does not repeat them.
    listed: Vec<Listed>,
    /// A labelled control of the app itself was listed (`ocr: auto`).
    app_control: bool,
    /// max_depth stopped the walk somewhere, so controls may lie deeper:
    /// too little is known to call the app inaccessible (`ocr: auto`).
    cut_short: bool,
    /// Collect modal dialogs met inside windows (first pass only).
    find_dialogs: bool,
    dialogs: Vec<(WindowInfo, UIElement)>,
}

impl Walk {
    fn new(options: StateOptions, find_dialogs: bool) -> Self {
        Self {
            options,
            next_id: 0,
            rows: Vec::new(),
            skipped: 0,
            listed: Vec::new(),
            app_control: false,
            cut_short: false,
            find_dialogs,
            dialogs: Vec::new(),
        }
    }
}

/// Whether an element is a control of the app itself, for `ocr: auto`: an
/// enabled control with a label (text inputs need none). Static text and bare
/// groups or panes do not count, and the caller leaves out the title bar's
/// own buttons.
fn is_app_control(control_type: &str, name: &str, enabled: bool) -> bool {
    enabled
        && match control_type {
            "Edit" | "Document" => true,
            "Button" | "CheckBox" | "ComboBox" | "DataItem" | "Hyperlink" | "ListItem" | "MenuItem"
            | "RadioButton" | "Slider" | "Spinner" | "SplitButton" | "TabItem" | "TreeItem" => {
                !name.trim().is_empty()
            }
            _ => false,
        }
}

/// What one `press_key` call sends, before it becomes `SendInput` records.
///
/// Built directly from virtual-key codes rather than the `uiautomation` key
/// syntax: that syntax only knows a few dozen names (anything else was typed as
/// literal text, so `pageup` typed "pageup") and treats `{`, `}`, `(` and `)` as
/// markup. Virtual keys have neither problem.
#[derive(Debug, PartialEq, Eq)]
struct KeyPlan {
    /// Virtual keys held for the duration of the press, in press order.
    modifiers: Vec<u16>,
    stroke: Stroke,
}

#[derive(Debug, PartialEq, Eq)]
enum Stroke {
    /// A virtual key; `extended` sets KEYEVENTF_EXTENDEDKEY, which navigation
    /// keys need so they are not read as their numeric-keypad twins.
    Vk { vk: u16, extended: bool },
    /// A character the active layout has no key for; sent as KEYEVENTF_UNICODE.
    Unicode(char),
}

const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_LWIN: u16 = 0x5B;

/// 5 → "5", 2.5 → "2.5": a range value as the result says it.
fn trim_number(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The process a window belongs to, or 0.
fn window_pid(window: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

/// Translate the tool's modifier names into virtual keys.
///
/// `cmd` maps to Win rather than failing: models trained on macOS reach for it
/// constantly, and Win is the closest analogue.
///
/// Unknown modifiers are rejected (except `fn`, which has no synthetic
/// equivalent and is intentionally ignored) so a typo like `ctl` cannot
/// silently send the bare key while reporting success.
fn modifier_vks(modifiers: &[String]) -> Result<Vec<u16>> {
    let mut held = Vec::new();
    for modifier in modifiers {
        let vk = match modifier.to_lowercase().as_str() {
            "cmd" | "command" | "win" | "super" | "meta" => VK_LWIN,
            "ctrl" | "control" => VK_CONTROL,
            "alt" | "option" => VK_MENU,
            "shift" => VK_SHIFT,
            // `fn` has no synthetic equivalent on Windows; dropping it is better
            // than refusing an otherwise valid chord.
            "fn" => continue,
            other => {
                return Err(DesktopError::new(format!(
                    "unsupported modifier '{other}' — use ctrl, shift, alt, or cmd"
                )));
            }
        };
        if !held.contains(&vk) {
            held.push(vk);
        }
    }
    Ok(held)
}

/// Virtual key for a named key, and whether it is an extended key.
fn named_vk(named: Named) -> Option<(u16, bool)> {
    Some(match named {
        Named::Return => (0x0D, false),
        Named::Tab => (0x09, false),
        Named::Escape => (0x1B, false),
        Named::Space => (0x20, false),
        Named::Backspace => (0x08, false),
        Named::Delete | Named::ForwardDelete => (0x2E, true),
        Named::PageUp => (0x21, true),
        Named::PageDown => (0x22, true),
        Named::End => (0x23, true),
        Named::Home => (0x24, true),
        Named::Left => (0x25, true),
        Named::Up => (0x26, true),
        Named::Right => (0x27, true),
        Named::Down => (0x28, true),
        Named::Insert => (0x2D, true),
        // VK_F1 is 0x70 and F1–F24 are contiguous.
        Named::F(n) if (1..=24).contains(&n) => (0x70 + u16::from(n) - 1, false),
        Named::F(_) => return None,
        Named::Numpad(digit) if digit <= 9 => (0x60 + u16::from(digit), false),
        Named::Numpad(_) => return None,
        Named::NumpadMultiply => (0x6A, false),
        Named::NumpadAdd => (0x6B, false),
        Named::NumpadSubtract => (0x6D, false),
        Named::NumpadDecimal => (0x6E, false),
        Named::NumpadDivide => (0x6F, true),
        // The keypad Enter is VK_RETURN flagged as extended.
        Named::NumpadEnter => (0x0D, true),
        // PC keypads have no equals key.
        Named::NumpadEquals => return None,
    })
}

/// Resolve a character through the active keyboard layout: its virtual key plus
/// the shift/ctrl/alt state VkKeyScanW says produces it. `None` when the layout
/// has no key for it.
fn layout_vk(character: char) -> Option<(u16, Vec<u16>)> {
    let mut units = [0u16; 2];
    let encoded = character.encode_utf16(&mut units);
    if encoded.len() != 1 {
        return None;
    }
    let scan = unsafe { VkKeyScanW(encoded[0]) };
    if scan == -1 {
        return None;
    }
    let vk = (scan as u16) & 0xFF;
    let state = ((scan as u16) >> 8) & 0xFF;
    let mut extra = Vec::new();
    if state & 0x01 != 0 {
        extra.push(VK_SHIFT);
    }
    if state & 0x02 != 0 {
        extra.push(VK_CONTROL);
    }
    if state & 0x04 != 0 {
        extra.push(VK_MENU);
    }
    Some((vk, extra))
}

fn key_plan(
    key: &str,
    modifiers: &[String],
    layout: impl Fn(char) -> Option<(u16, Vec<u16>)>,
) -> Result<KeyPlan> {
    let mut held = modifier_vks(modifiers)?;
    let parsed = keys::parse(key).ok_or_else(|| {
        DesktopError::new(format!(
            "unsupported key '{key}' — use a single character or a named key (enter, pageup, f5, comma, numpad1, …)"
        ))
    })?;
    let stroke = match parsed {
        Key::Named(named) => {
            let (vk, extended) = named_vk(named).ok_or_else(|| {
                DesktopError::new(format!("'{key}' has no equivalent key on Windows"))
            })?;
            Stroke::Vk { vk, extended }
        }
        Key::Char(character) => {
            // A chord names the key, not the character: ctrl+S means ctrl+s,
            // matching macOS, rather than ctrl+shift+s.
            let character = if held.is_empty() {
                character
            } else {
                character.to_ascii_lowercase()
            };
            match layout(character) {
                Some((vk, extra)) => {
                    for modifier in extra {
                        if !held.contains(&modifier) {
                            held.push(modifier);
                        }
                    }
                    Stroke::Vk { vk, extended: false }
                }
                None if held.is_empty() => Stroke::Unicode(character),
                None => {
                    return Err(DesktopError::new(format!(
                        "'{key}' is not on the current keyboard layout, so it cannot be combined with modifiers"
                    )));
                }
            }
        }
    };
    Ok(KeyPlan { modifiers: held, stroke })
}

fn keyboard_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: super::user_keys::AGENT_INPUT,
            },
        },
    }
}

fn vk_input(vk: u16, extended: bool, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16;
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended || vk == VK_LWIN {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard_input(vk, scan, flags)
}

/// Send a plan as one `SendInput` batch, so the user's own keystrokes cannot
/// interleave with the chord and modifiers are always released.
fn send_key_plan(plan: &KeyPlan) -> Result<()> {
    let mut inputs = Vec::new();
    for vk in &plan.modifiers {
        inputs.push(vk_input(*vk, false, false));
    }
    match plan.stroke {
        Stroke::Vk { vk, extended } => {
            inputs.push(vk_input(vk, extended, false));
            inputs.push(vk_input(vk, extended, true));
        }
        Stroke::Unicode(character) => {
            let mut units = [0u16; 2];
            for unit in character.encode_utf16(&mut units).iter() {
                inputs.push(keyboard_input(0, *unit, KEYEVENTF_UNICODE));
                inputs.push(keyboard_input(0, *unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
        }
    }
    for vk in plan.modifiers.iter().rev() {
        inputs.push(vk_input(*vk, false, true));
    }
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(DesktopError::new(
            "the system rejected the synthetic key press — a higher-integrity window (an elevated \
             app or UAC prompt) may have focus",
        ));
    }
    Ok(())
}

/// Every character of `text` as a KEYEVENTF_UNICODE press, except line breaks
/// and tabs, which are sent as the Return and Tab keys because apps act on the
/// key, not the character. "\r\n" is one Return.
fn text_inputs(text: &str) -> Vec<INPUT> {
    let mut inputs = Vec::new();
    let mut previous = '\0';
    for character in text.chars() {
        let after_cr = previous == '\r';
        previous = character;
        let vk = match character {
            '\n' if after_cr => continue,
            '\r' | '\n' => 0x0D,
            '\t' => 0x09,
            _ => {
                let mut units = [0u16; 2];
                for unit in character.encode_utf16(&mut units).iter() {
                    inputs.push(keyboard_input(0, *unit, KEYEVENTF_UNICODE));
                    inputs.push(keyboard_input(0, *unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
                continue;
            }
        };
        inputs.push(vk_input(vk, false, false));
        inputs.push(vk_input(vk, false, true));
    }
    inputs
}

/// What a field holds, through UI Automation, for checking typed text. Never
/// a password field: its value is not read at all, let alone compared.
fn read_field(field: &UIElement) -> Option<String> {
    if field.is_password().unwrap_or(true) {
        return None;
    }
    if let Ok(value) = field.get_pattern::<UIValuePattern>().and_then(|pattern| pattern.get_value()) {
        return Some(value);
    }
    field
        .get_pattern::<UITextPattern>()
        .and_then(|pattern| pattern.get_document_range())
        .and_then(|range| range.get_text(-1))
        .ok()
}

/// The least time to wait after a burst whose text could not be confirmed in
/// the field, scaled to its length.
fn typing_settle(text: &str) -> std::time::Duration {
    std::time::Duration::from_millis((40 + text.chars().count() as u64 / 4).min(1500))
}

/// Watch `field` until it holds `text` or a budget scaled to the text runs
/// out. There is no "stopped changing" shortcut: a browser fills in its
/// accessibility tree only once the page's main thread is free, so while a
/// slow page works through the burst the value can sit still for a second or
/// more and then jump to the whole text. Anything short of verified waits at
/// least `settle`.
fn await_typed(field: Option<&UIElement>, text: &str, before: Option<&str>, settle: std::time::Duration) -> typed::TypedCheck {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let unverified = |check| {
        if let Some(rest) = settle.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
        check
    };
    let mut last = field.and_then(read_field);
    let (Some(field), Some(_)) = (field, &last) else {
        return unverified(typed::check_typed(text, before, None));
    };
    let budget = Duration::from_millis((1500 + text.chars().count() as u64 * 10).min(6000));
    loop {
        let check = typed::check_typed(text, before, last.as_deref());
        match check {
            // An autocomplete fills in right after the keystroke that set it
            // off: look once more before calling the field exactly typed (#69).
            typed::TypedCheck::Verified => {
                std::thread::sleep(Duration::from_millis(80));
                let late = read_field(field).map(|now| typed::check_typed(text, before, Some(&now)));
                return match late {
                    Some(completed @ typed::TypedCheck::Completed { .. }) => completed,
                    _ => check,
                };
            }
            typed::TypedCheck::Completed { .. } => return check,
            // Nothing waiting can change (a Tab in the text, say).
            typed::TypedCheck::Unverified(_) => return unverified(check),
            typed::TypedCheck::Incomplete { .. } if start.elapsed() >= budget => return check,
            typed::TypedCheck::Incomplete { .. } => {}
        }
        std::thread::sleep(Duration::from_millis(40));
        // A read that fails now and then (a browser rebuilding its tree) is
        // not a change; keep the last value seen.
        if let Some(now) = read_field(field) {
            last = Some(now);
        }
    }
}

/// Send keystrokes in as few `SendInput` calls as possible. Each call is
/// atomic: the user's own keys cannot land in the middle of it.
fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    for chunk in inputs.chunks(2000) {
        let sent = unsafe { SendInput(chunk, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != chunk.len() {
            return Err(DesktopError::new(
                "the system rejected the synthetic keystrokes — a higher-integrity window (an \
                 elevated app or UAC prompt) may have focus",
            ));
        }
    }
    Ok(())
}

/// Wait until `window`'s thread has handled the messages its activation sent
/// it (a WM_NULL round trip is answered after them), plus a little time for
/// the focus and caret changes those post.
fn settle_activation(window: HWND, ms: u64) {
    unsafe {
        let _ = SendMessageTimeoutW(window, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 250, None);
    }
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// An unassigned virtual key. Sending it makes this process the source of the
/// last input event, which lets it take the foreground, and no app acts on it
/// (UI Automation's SetFocus sends the same key for the same reason).
pub(super) const UNLOCK_VK: u16 = 0xB9;

/// Make `window` the foreground window. Windows refuses that to a process
/// that does not own the foreground, so on refusal this sends `UNLOCK_VK` and
/// tries again, then briefly attaches to the foreground thread's input, which
/// also lifts the lock (AutoHotkey's WinActivate does the same).
fn bring_forward(window: HWND) -> bool {
    unsafe {
        if GetForegroundWindow() == window {
            return true;
        }
        if SetForegroundWindow(window).as_bool() && GetForegroundWindow() == window {
            return true;
        }
        let unlock = [vk_input(UNLOCK_VK, false, false), vk_input(UNLOCK_VK, false, true)];
        if SendInput(&unlock, std::mem::size_of::<INPUT>() as i32) == 2 {
            for _ in 0..5 {
                if SetForegroundWindow(window).as_bool() && GetForegroundWindow() == window {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let foreground = GetForegroundWindow();
        let theirs = GetWindowThreadProcessId(foreground, None);
        let ours = GetCurrentThreadId();
        // AttachThreadInput fails for a thread with no message queue, and this
        // server's thread has none until it peeks.
        let mut message = MSG::default();
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        if theirs != 0 && theirs != ours && AttachThreadInput(ours, theirs, true).as_bool() {
            let _ = SetForegroundWindow(window);
            let _ = AttachThreadInput(ours, theirs, false);
        }
        GetForegroundWindow() == window
    }
}

impl WindowsDesktop {
    /// Bring `window` forward with keyboard focus, and say which window is in
    /// front afterwards. `requested` is the window_id the caller asked for.
    fn bring_window_forward(&mut self, app: &str, pid: u32, window: HWND, requested: Option<u64>) -> Result<String> {
        crate::policy::check_foreground(&format!("bring {app} to the front"))?;
        // Only a minimized window needs restoring; SW_RESTORE on a maximized
        // one would shrink it back to its normal size.
        if unsafe { IsIconic(window) }.as_bool() {
            unsafe {
                let _ = ShowWindow(window, SW_RESTORE);
            }
        }
        // Judged by what is in front afterwards, not by SetForegroundWindow's
        // return value: a process that cannot reach the user's desktop is told
        // yes and changes nothing. The window's own popup coming forward (an
        // owned dialog taking activation) still counts; without a requested
        // window, any window of the app does.
        let raised = self.activate(window) || {
            let front = unsafe { GetForegroundWindow() };
            match requested {
                Some(_) => (unsafe { GetAncestor(front, GA_ROOTOWNER) }) == window,
                None => window_pid(front) == pid,
            }
        };
        let warning = super::desktop_access_warning();
        if !raised {
            // Windows refuses foreground changes from background processes in
            // some states; say so rather than claim a success the model can see
            // is false in the next screenshot.
            return Err(DesktopError::new(match warning {
                Some(warning) => format!("{app} did not come forward — {warning}"),
                None => format!(
                    "Windows refused to bring {app} forward — click its taskbar button, or try again \
                     after interacting with the desktop"
                ),
            }));
        }
        self.input_window = Some(window.0 as isize);
        // Name what is in front now, so focus-sensitive work (a global hotkey
        // reading the foreground window) can be checked before it runs (#33).
        let front = describe_window(unsafe { GetForegroundWindow() });
        Ok(match warning {
            Some(warning) => format!("activated {app} (pid {pid}); in front: {front}, but {warning}"),
            None => format!("activated {app} (pid {pid}); in front: {front}"),
        })
    }
}

/// See every coordinate in physical pixels (#31). A process that is not DPI
/// aware gets window, cursor and UI Automation coordinates scaled down by the
/// display scale, while captures, and the DWM frame bounds xcap reports for
/// them, stay physical: at 125% a point seen at screenshot pixel (600, 550)
/// had to be clicked at (480, 440). Per-monitor awareness puts screenshots,
/// element bounds, clicks and window lookups in one space. Call it before
/// this process creates a window; it fails harmlessly if a manifest already
/// set the awareness.
pub fn use_physical_pixels() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// The point to put in a mouse message posted to `hwnd`, from its physical
/// client coordinates. A window that is not per-monitor DPI aware reads mouse
/// messages in its own scaled coordinates, which Windows converts real input
/// into for it; posted messages are not converted, so do it here.
fn message_point(hwnd: HWND, client: POINT) -> POINT {
    let window_dpi = unsafe { GetDpiForWindow(hwnd) };
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_err() {
        return client;
    }
    scale_point(client, window_dpi, dpi_x)
}

/// A window's id as get_app_state lists it and activate_app takes it: its
/// handle, which stays the same for as long as the window exists.
fn window_id(window: HWND) -> usize {
    window.0 as usize
}

/// `"title" (window_id N)`, for results that say where focus or keys went.
fn describe_window(window: HWND) -> String {
    if window.0.is_null() {
        return "no window".to_string();
    }
    format!("\"{}\" (window_id {})", truncate(&window_title(window), 80), window_id(window))
}

/// The title as the system has it, without asking the window.
fn window_title(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetWindowTextW(window, &mut buffer) }.max(0) as usize;
    String::from_utf16_lossy(&buffer[..len])
}

/// The section header of a window that did not answer.
fn silent_header(window: &WindowInfo) -> String {
    let (title, id) = (window_title(window.hwnd), window_id(window.hwnd));
    format!("── window {}: \"{title}\"  window_id={id} — not responding", window.index)
}

/// Whether a screen point is on an attached display. The real cursor is
/// clamped to the screens, so a point off them would click somewhere else.
fn on_display(x: f64, y: f64) -> bool {
    let point = POINT { x: x.round() as i32, y: y.round() as i32 };
    !unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }.is_invalid()
}

fn check_display_point(x: f64, y: f64) -> Result<()> {
    if on_display(x, y) {
        return Ok(());
    }
    Err(DesktopError::new(format!(
        "({x:.0}, {y:.0}) is not on any display, so nothing was done. Take coordinates from a screenshot's \
         mapping line or from list_displays, or act on an element id from get_app_state"
    )))
}

/// Whether `(x, y)` lies inside `rect` (right and bottom edges excluded).
fn point_in_rect(x: f64, y: f64, rect: &RECT) -> bool {
    x >= f64::from(rect.left) && x < f64::from(rect.right) && y >= f64::from(rect.top) && y < f64::from(rect.bottom)
}

/// `point` scaled from `from_dpi` to `to_dpi`; unchanged when either is unknown.
fn scale_point(point: POINT, to_dpi: u32, from_dpi: u32) -> POINT {
    if to_dpi == 0 || from_dpi == 0 || to_dpi == from_dpi {
        return point;
    }
    let scale = |value: i32| (f64::from(value) * f64::from(to_dpi) / f64::from(from_dpi)).round() as i32;
    POINT { x: scale(point.x), y: scale(point.y) }
}

impl Desktop for WindowsDesktop {
    fn list_apps(&mut self) -> Result<String> {
        Ok(format_app_list(apps::list_apps()?))
    }

    fn resolve_pid(&mut self, app: &str) -> Result<u32> {
        apps::resolve_pid(app)
    }

    fn snapshot_app(&self) -> Option<(u32, String)> {
        self.snapshot_app.clone()
    }

    fn receiver(&mut self, at: InputAt) -> Option<u32> {
        let window = match at {
            // Where type_text and press_key send keys: the window last clicked
            // or activated, else the one in front.
            InputAt::Keyboard => self
                .input_window
                .map(|raw| HWND(raw as *mut _))
                .filter(|window| unsafe { IsWindow(Some(*window)) }.as_bool())
                .unwrap_or_else(|| unsafe { GetForegroundWindow() }),
            InputAt::Pointer => {
                let mut point = POINT::default();
                unsafe { GetCursorPos(&mut point) }.ok()?;
                Self::root_at(f64::from(point.x), f64::from(point.y))?
            }
            InputAt::Screen(x, y) => Self::root_at(x, y)?,
        };
        let pid = window_pid(window);
        (pid != 0).then_some(pid)
    }

    fn get_app_state(&mut self, app: &str, options: &StateOptions) -> Result<String> {
        // Ids are per-snapshot, so previous handles must not resolve — clear
        // before resolve_pid so a failed lookup cannot leave stale ids.
        self.registry.clear();
        self.snapshot_app = None;
        let pid = apps::resolve_pid(app)?;
        self.snapshot_app = Some((pid, app.to_string()));
        // Hooked from here on, so return_state can tell background events apart.
        crate::settle::observe(pid);
        let all = Self::top_level_windows(pid);
        if all.is_empty() {
            return Err(DesktopError::new(format!(
                "{app} (pid {pid}) has no visible window"
            )));
        }

        // A modal dialog blocks the window that owns it: list only the dialog,
        // since nothing behind it takes input until it is dismissed.
        let blocking = Self::blocking_dialogs(&all);
        let mut scoped = !blocking.is_empty();
        let windows: Vec<WindowInfo> = if scoped { blocking } else { all.clone() }
            .into_iter()
            .enumerate()
            .map(|(index, hwnd)| WindowInfo {
                hwnd,
                index,
                title: String::new(),
                minimized: unsafe { IsIconic(hwnd) }.as_bool(),
            })
            .collect();

        // One shared walk across every window: its element budget caps the
        // whole outline, not each window.
        let mut walk = Walk::new(*options, !scoped);
        let mut sections: Vec<(String, usize)> = Vec::new();
        let mut silent = SilentWindows::default();
        // Which dialogs scoped the read, named in the note (#44).
        let mut blockers: Vec<String> = Vec::new();
        for window in &windows {
            let Some(root) = self.window_node(window.hwnd, &mut silent) else {
                if silent.windows.contains(&window.hwnd) {
                    sections.push((silent_header(window), walk.rows.len()));
                }
                continue;
            };
            let window = WindowInfo { title: root.name.clone(), ..window.clone() };
            if scoped {
                blockers.push(outline::dialog_label(
                    "Window",
                    &window.title,
                    Some(&format!("window_id={}", window_id(window.hwnd))),
                ));
            }
            sections.push((
                format!("── window {}: \"{}\"  window_id={}", window.index, window.title, window_id(window.hwnd)),
                walk.rows.len(),
            ));
            self.walk_root(&mut walk, &root, &window);
        }

        // A dialog inside a window (a XAML ContentDialog, a modal web dialog)
        // blocks that window the same way. Start again, listing only the
        // dialogs of each window that has one; the app's other windows (a
        // second Chrome window, say) take input as before and stay whole (#44).
        let mut ocr_window = scoped.then(|| windows[0].hwnd);
        let mut ocr_clip: Option<Bounds> = None;
        let dialogs: Vec<(WindowInfo, UIElement)> = std::mem::take(&mut walk.dialogs)
            .into_iter()
            .filter(|(window, dialog)| Self::dialog_still_blocks(window.hwnd, dialog))
            .collect();
        if !dialogs.is_empty() {
            self.registry.clear();
            walk = Walk::new(*options, false);
            sections.clear();
            blockers.clear();
            scoped = true;
            for window in &windows {
                let in_window: Vec<&(WindowInfo, UIElement)> =
                    dialogs.iter().filter(|(owner, _)| owner.hwnd == window.hwnd).collect();
                if in_window.is_empty() {
                    let Some(root) = self.window_node(window.hwnd, &mut silent) else {
                        if silent.windows.contains(&window.hwnd) {
                            sections.push((silent_header(window), walk.rows.len()));
                        }
                        continue;
                    };
                    let window = WindowInfo { title: root.name.clone(), ..window.clone() };
                    sections.push((
                        format!("── window {}: \"{}\"  window_id={}", window.index, window.title, window_id(window.hwnd)),
                        walk.rows.len(),
                    ));
                    self.walk_root(&mut walk, &root, &window);
                    continue;
                }
                for (window, dialog) in in_window {
                    let dialog = dialog.clone();
                    let root = match &self.batch {
                        Some(batch) if steps_through(window.hwnd) => match dialog.build_updated_cache(&batch.request) {
                            Ok(dialog) => Node::stepped(dialog),
                            // Gone since the first read.
                            Err(_) => continue,
                        },
                        Some(batch) => {
                            dialog
                                .build_updated_cache(&batch.tree)
                                .map(Node::in_tree)
                                .or_else(|_| dialog.build_updated_cache(&batch.request).map(Node::cached))
                                .unwrap_or_else(|_| Node::live(dialog))
                        }
                        None => Node::live(dialog),
                    };
                    if ocr_window.is_none() {
                        ocr_window = Some(window.hwnd);
                        ocr_clip = root.bounds.filter(Bounds::has_area);
                    }
                    blockers.push(outline::dialog_label(
                        &root.control_type,
                        &root.name,
                        Some(&format!("window {} (window_id={})", window.index, window_id(window.hwnd))),
                    ));
                    sections.push((
                        format!(
                            "── window {}: \"{}\"  window_id={} — dialog \"{}\"",
                            window.index,
                            window.title,
                            window_id(window.hwnd),
                            truncate(&root.name, 120)
                        ),
                        walk.rows.len(),
                    ));
                    self.walk_root(&mut walk, &root, window);
                }
            }
        }

        let mut notes = Vec::new();
        if scoped {
            notes.push(outline::dialog_note(&blockers));
        }
        let unread: Vec<usize> =
            windows.iter().filter(|window| silent.windows.contains(&window.hwnd)).map(|window| window.index).collect();
        if !unread.is_empty() {
            notes.push(outline::silent_note(&unread));
        }
        let mut ocr_rows = Vec::new();
        let run_ocr = match options.ocr {
            OcrMode::Always => true,
            OcrMode::Never => false,
            OcrMode::Auto => !walk.app_control && !walk.cut_short && unread.is_empty(),
        };
        if run_ocr {
            // Any of the app's windows identifies the pid for the covered check.
            let ocr_target = ocr_window.unwrap_or(all[0]);
            match Self::read_text(pid, ocr_window) {
                Ok(found) => {
                    let found = found
                        .into_iter()
                        .filter(|line| {
                            let (x, y) = line.bounds.center();
                            ocr_clip.is_none_or(|clip| clip.contains(x, y))
                        })
                        .collect();
                    for line in outline::dedupe_ocr(found, &walk.listed) {
                        walk.next_id += 1;
                        self.registry.insert(walk.next_id, Entry::Ocr { center: line.bounds.center(), window: ocr_target });
                        ocr_rows.push(outline::ocr_row(walk.next_id, &line.text));
                    }
                }
                Err(reason) if options.ocr == OcrMode::Always => notes.push(outline::ocr_unavailable_note(&reason)),
                // Under auto, OCR is a bonus: say nothing when it cannot run.
                Err(_) => {}
            }
        }

        let mut lines = vec![format!("{app} (pid {pid}), {} window(s)", all.len())];
        lines.extend(notes);
        for (index, (header, start)) in sections.iter().enumerate() {
            let end = sections.get(index + 1).map_or(walk.rows.len(), |next| next.1);
            lines.push(String::new());
            lines.push(header.clone());
            lines.extend(walk.rows[*start..end].iter().cloned());
        }
        if walk.skipped > 0 {
            lines.push(outline::offscreen_line(walk.skipped));
        }
        if !ocr_rows.is_empty() {
            lines.push(String::new());
            lines.push(outline::OCR_HEADER.to_string());
            lines.extend(ocr_rows);
        }

        // Nothing listed because nothing answered: the note says so.
        if walk.next_id == 0 && unread.is_empty() {
            lines.push(String::new());
            // A sandboxed or other-desktop process gets this same empty tree
            // for every app; say why instead of suggesting a screenshot that
            // will come back black too.
            lines.push(match super::desktop_access_warning() {
                Some(warning) => format!("no interactive elements found — {warning}"),
                None => "no interactive elements found — the app may render its own UI, so use screenshot \
                         and click with coordinates"
                    .to_string(),
            });
        }
        Ok(lines.join("\n"))
    }

    fn activate_app(&mut self, app: &str) -> Result<String> {
        let pid = apps::resolve_pid(app)?;
        let windows = Self::top_level_windows(pid);
        let window = *windows.first().ok_or_else(|| {
            DesktopError::new(format!("{app} (pid {pid}) has no window to activate"))
        })?;
        self.bring_window_forward(app, pid, window, None)
    }

    fn activate_window(&mut self, app: &str, id: u64) -> Result<String> {
        let pid = apps::resolve_pid(app)?;
        let window = HWND(id as usize as *mut _);
        let open = unsafe { IsWindow(Some(window)) }.as_bool()
            && unsafe { IsWindowVisible(window) }.as_bool()
            && window_pid(window) == pid;
        if !open {
            return Err(DesktopError::new(format!(
                "window_id {id} is not an open window of {app} (pid {pid}) — call get_app_state on {app} to see \
                 its windows and their window_id"
            )));
        }
        self.bring_window_forward(app, pid, window, Some(id))
    }

    fn click(&mut self, target: Point, click_count: u32) -> Result<String> {
        let (x, y) = match target {
            Point::Screen(x, y) => {
                check_display_point(x, y)?;
                self.input_window = Self::root_at(x, y).map(|root| root.0 as isize);
                (x, y)
            }
            Point::Element(id) => {
                let resolved = self.resolve(id)?;
                self.input_window = Some(match &resolved {
                    Target::Element { window, .. } | Target::Ocr { window, .. } => window.0 as isize,
                });
                // An element press goes through the control's own Invoke
                // handler, which is far more reliable than a synthetic click
                // landing on the right pixel. Remote control skips it: the
                // viewer is aiming at a pixel they can see, and an Invoke would
                // fire a different control than the one under them.
                if let Target::Element { element, window, minimized } = &resolved
                    && !identity::remote_control()
                    && click_count == 1
                    && let Some(done) = Self::press_through_patterns(id, element, *window, *minimized)
                {
                    return Ok(done);
                }
                self.target_point(id, &resolved)?
            }
        };
        AgentCursor::shared().press(x, y);
        // Prefer window-message delivery so the user's cursor stays put --
        // unless this is remote control, where moving the cursor is the point.
        if !identity::remote_control() && click_count <= 1 && Self::background_button(x, y, Button::Left, Mods::default()) {
            return Ok(format!("clicked at ({x:.0}, {y:.0}) in background"));
        }

        let mouse = Mouse::default();
        Self::jump_cursor(x, y)?;
        for _ in 0..click_count.max(1) {
            mouse
                .click_button(MouseButton::LEFT)
                .map_err(|error| DesktopError::new(format!("click failed: {error}")))?;
        }
        Ok(format!(
            "clicked at ({:.0}, {:.0}) via cursor{}",
            x,
            y,
            if click_count > 1 {
                format!(" x{click_count}")
            } else {
                String::new()
            }
        ))
    }

    fn right_click(&mut self, target: Point) -> Result<String> {
        let (x, y) = self.point_coordinates(target)?;
        // Keys that follow (arrows and Return through the menu) belong to the
        // window that owns it.
        self.input_window = Self::root_at(x, y).map(|root| root.0 as isize);
        AgentCursor::shared().press(x, y);
        if !identity::remote_control() && Self::background_button(x, y, Button::Right, Mods::default()) {
            return Ok(format!("right-clicked at ({x:.0}, {y:.0}) in background"));
        }
        Self::jump_cursor(x, y)?;
        Mouse::default()
            .click_button(MouseButton::RIGHT)
            .map_err(|error| DesktopError::new(format!("right click failed: {error}")))?;
        Ok(format!("right-clicked at ({x:.0}, {y:.0}) via cursor"))
    }

    fn locate(&mut self, target: Point) -> Result<(f64, f64)> {
        self.point_coordinates(target)
    }

    fn hover(&mut self, target: Point) -> Result<String> {
        let (x, y) = self.point_coordinates(target)?;
        AgentCursor::shared().show(x, y);
        // A posted WM_MOUSEMOVE lets hover-revealed controls (menus, toolbars,
        // tooltips) react without moving the user's cursor.
        if !identity::remote_control() && Self::background_hover(x, y) {
            return Ok(format!(
                "hovering at ({x:.0}, {y:.0}) in background — call get_app_state or screenshot to see what appeared"
            ));
        }
        Self::jump_cursor(x, y)?;
        Ok(format!(
            "hovering at ({x:.0}, {y:.0}) via cursor — call get_app_state or screenshot to see what appeared"
        ))
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<String> {
        self.drag_with(from, to, Mods::default())
    }

    fn click_with(&mut self, target: Point, click_count: u32, button: Button, mods: Mods) -> Result<String> {
        let (x, y) = self.point_coordinates(target)?;
        self.input_window = Self::root_at(x, y).map(|root| root.0 as isize);
        AgentCursor::shared().press(x, y);
        let what = match target {
            Point::Element(id) => format!("e{id}"),
            Point::Screen(..) => format!("at ({x:.0}, {y:.0})"),
        };
        let extras = format!("{}{}", count_suffix(click_count), describe_extras(button, mods));
        // Held keys go into the target thread's key state (with_thread_mods);
        // double clicks need real input.
        if !identity::remote_control()
            && click_count <= 1
            && Self::background_button(x, y, button, mods)
        {
            return Ok(format!("clicked {what} in background{extras}"));
        }
        Self::jump_cursor(x, y)?;
        let (down, up) = match button {
            Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        };
        Self::with_held_mods(mods, || {
            for _ in 0..click_count.max(1) {
                Self::mouse_button(down)?;
                Self::mouse_button(up)?;
            }
            Ok(())
        })?;
        Ok(format!("clicked {what} via cursor{extras}"))
    }

    fn drag_with(&mut self, from: Point, to: Point, mods: Mods) -> Result<String> {
        let (from_x, from_y) = self.point_coordinates(from)?;
        let (to_x, to_y) = self.point_coordinates(to)?;
        let extras = describe_extras(Button::Left, mods);
        AgentCursor::shared().show(from_x, from_y);
        if !identity::remote_control()
            && Self::background_drag_with((from_x, from_y), (to_x, to_y), mods)
        {
            AgentCursor::shared().press(to_x, to_y);
            return Ok(format!("dragged ({from_x:.0}, {from_y:.0}) → ({to_x:.0}, {to_y:.0}) in background{extras}"));
        }
        // Everything else (Chromium, WPF, UWP, drags between windows) only
        // responds to real mouse input, which moves the user's pointer.
        // Fly overlay to the end before the real drag starts (button still up).
        AgentCursor::shared().press(to_x, to_y);
        Self::with_held_mods(mods, || Self::cursor_drag((from_x, from_y), (to_x, to_y)))
            .map_err(|error| DesktopError::new(format!("drag failed: {error}")))?;
        Ok(format!("dragged ({from_x:.0}, {from_y:.0}) → ({to_x:.0}, {to_y:.0}) via cursor{extras}"))
    }

    fn scroll_with(&mut self, direction: ScrollDirection, amount: i32, element: Option<u32>, mods: Mods) -> Result<String> {
        if mods.is_empty() {
            return self.scroll(direction, amount, element);
        }
        let (horizontal, vertical) = direction.deltas(amount);
        let label = format!("scrolled {direction:?} by {amount}").to_lowercase();
        let extras = describe_extras(Button::Left, mods);
        let wheel = || Self::scroll_wheel(horizontal, vertical);
        if let Some(id) = element {
            let resolved = self.resolve(id)?;
            let (x, y) = self.target_point(id, &resolved)?;
            AgentCursor::shared().show(x, y);
            if !identity::remote_control() && Self::post_wheel_with(x, y, horizontal, vertical, mods) {
                return Ok(format!("{label} in background{extras}"));
            }
            Self::jump_cursor(x, y)?;
            Self::with_held_mods(mods, wheel)?;
            return Ok(format!("{label} via cursor{extras}"));
        }
        Self::with_held_mods(mods, wheel)?;
        Ok(format!("{label} at the pointer{extras}"))
    }

    fn perform_action(&mut self, id: u32, action: ElementAction) -> Result<String> {
        let Target::Element { element, window, .. } = self.resolve(id)? else {
            return Err(outline::ocr_id_error(id));
        };
        let role = element.get_control_type().map(|control| format!("{control:?}")).unwrap_or_default();
        let name = element.get_name().unwrap_or_default();
        // A WPF or WinUI expander lists its header as a toggle button; the
        // expand and collapse pattern is on the expander that holds it.
        let expander = self.expand_collapse_owner(&element);
        let unsupported = || {
            let mut supported = Self::supported_actions(&element);
            if expander.is_some() && !supported.contains(&ElementAction::Expand) {
                supported.extend([ElementAction::Expand, ElementAction::Collapse]);
            }
            unsupported_action(action, id, &role, &name, &supported)
        };
        let failed = |error: uiautomation::Error| DesktopError::new(format!("{} e{id} failed: {error}", action.name()));
        let done = |detail: String| format!("{} e{id}{detail}", action.past());
        // Whether the app finished handling the action.
        let finished = |answer: Option<uiautomation::Result<()>>| answer.transpose().map(|answer| answer.is_some()).map_err(failed);
        let busy = || Ok(done(STILL_BUSY.to_string()));
        match action {
            ElementAction::Press => {
                let answer = if let Ok(invoke) = element.get_pattern::<UIInvokePattern>() {
                    Self::invoke(&element, window, invoke)
                } else if let Ok(toggle) = element.get_pattern::<UITogglePattern>() {
                    act_on(window, move || toggle.toggle())
                } else if let Ok(item) = element.get_pattern::<UISelectionItemPattern>() {
                    act_on(window, move || item.select())
                } else {
                    return Err(unsupported());
                };
                if finished(answer)? { Ok(done(String::new())) } else { busy() }
            }
            ElementAction::Toggle => {
                let toggle = element.get_pattern::<UITogglePattern>().map_err(|_| unsupported())?;
                let press = toggle.clone();
                if !finished(act_on(window, move || press.toggle()))? {
                    return busy();
                }
                let now = toggle.get_toggle_state().map(|state| format!(" (now {})", format!("{state:?}").to_lowercase()));
                Ok(done(now.unwrap_or_default()))
            }
            ElementAction::Expand | ElementAction::Collapse => {
                let pattern = expander.as_ref().ok_or_else(unsupported)?;
                let want = if action == ElementAction::Expand { "Expanded" } else { "Collapsed" };
                if pattern.get_state().map(|state| format!("{state:?}")).is_ok_and(|state| state == want) {
                    return Ok(format!("e{id} is already {}", want.to_lowercase()));
                }
                let pattern = pattern.clone();
                let answer = act_on(window, move || if action == ElementAction::Expand { pattern.expand() } else { pattern.collapse() });
                if finished(answer)? { Ok(done(String::new())) } else { busy() }
            }
            ElementAction::Select => {
                let item = element.get_pattern::<UISelectionItemPattern>().map_err(|_| unsupported())?;
                if finished(act_on(window, move || item.select()))? { Ok(done(String::new())) } else { busy() }
            }
            ElementAction::ScrollIntoView => {
                element.get_pattern::<UIScrollItemPattern>().map_err(|_| unsupported())?.scroll_into_view().map_err(failed)?;
                Ok(done(String::new()))
            }
            ElementAction::Increment | ElementAction::Decrement if element.get_pattern::<UIRangeValuePattern>().is_err() => {
                let (control, vertical) = Self::stepper_window(&element).ok_or_else(unsupported)?;
                // VK_RIGHT/VK_LEFT, or VK_UP/VK_DOWN for a spinner.
                let key: usize = match (action == ElementAction::Increment, vertical) {
                    (true, false) => 0x27,
                    (false, false) => 0x25,
                    (true, true) => 0x26,
                    (false, true) => 0x28,
                };
                let sent = Self::send_now(control, 0x0100 /* WM_KEYDOWN */, key, LPARAM(1))
                    && Self::send_now(control, 0x0101 /* WM_KEYUP */, key, LPARAM((1 | (0xC000_0000u32 as i64)) as isize));
                if !sent {
                    return Err(DesktopError::new(format!("{} e{id} failed: its window did not take the key", action.name())));
                }
                let now = element.get_pattern::<UIValuePattern>().and_then(|value| value.get_value()).ok();
                Ok(done(now.filter(|now| !now.is_empty()).map(|now| format!(" (now {now})")).unwrap_or_default()))
            }
            ElementAction::Increment | ElementAction::Decrement => {
                let range = element.get_pattern::<UIRangeValuePattern>().map_err(|_| unsupported())?;
                let value = range.get_value().map_err(failed)?;
                let step = [range.get_small_change().unwrap_or(0.0), range.get_large_change().unwrap_or(0.0), 1.0]
                    .into_iter()
                    .find(|step| step.is_finite() && *step > 0.0)
                    .unwrap_or(1.0);
                let target = if action == ElementAction::Increment { value + step } else { value - step };
                let low = range.get_minimum().unwrap_or(f64::MIN);
                let high = range.get_maximum().unwrap_or(f64::MAX);
                let target = target.clamp(low.min(high), high.max(low));
                let setter = range.clone();
                if !finished(act_on(window, move || setter.set_value(target)))? {
                    return busy();
                }
                let now = range.get_value().unwrap_or(target);
                Ok(done(format!(" to {}", trim_number(now))))
            }
            ElementAction::Raise => {
                crate::policy::check_foreground("bring a window to the front")?;
                if !bring_forward(window) {
                    return Err(DesktopError::new(format!("could not bring the window of e{id} forward")));
                }
                Ok(done(String::new()))
            }
            ElementAction::ShowMenu => Err(DesktopError::new(format!(
                "show_menu has no UI Automation equivalent on Windows — use right_click on e{id}"
            ))),
            ElementAction::Confirm | ElementAction::Cancel => Err(unsupported()),
        }
    }

    fn invoke_menu(&mut self, app: &str, path: &[String]) -> Result<String> {
        let pid = apps::resolve_pid(app)?;
        let bars = self.control_condition(ControlType::MenuBar)?;
        // A classic window has two menu bars: its title bar's system menu and
        // the app's own. Only the app's counts.
        let mut silent = SilentWindows::default();
        let bar = Self::top_level_windows(pid).into_iter().find_map(|window| {
            if !silent.may_ask(window) {
                return None;
            }
            let root = self.automation.element_from_handle(Handle::from(window.0 as isize)).ok()?;
            let found = if steps_through(window) {
                let mut found = Vec::new();
                let mut level = vec![(root, 0)];
                while let Some((element, depth)) = level.pop() {
                    for node in self.step_children(&element) {
                        if node.control_type == "MenuBar" {
                            found.push(node.element);
                        } else if depth < 12 {
                            level.push((node.element, depth + 1));
                        }
                    }
                }
                found
            } else {
                root.find_all(TreeScope::Descendants, &bars).ok()?
            };
            found
                .into_iter()
                .find(|bar| !bar.get_name().unwrap_or_default().to_lowercase().contains("system"))
                .map(|bar| (window, bar))
        });
        let stepped = bar.as_ref().is_some_and(|(window, _)| steps_through(*window));
        let (window, mut container) = bar.ok_or_else(|| {
            if !silent.windows.is_empty() {
                return outline::silent_error(app);
            }
            DesktopError::new(format!(
                "{app} exposes no menu bar to UI Automation — use press_key with the item's keyboard shortcut, or click it"
            ))
        })?;
        let close = |opened: &[UIElement]| {
            for item in opened.iter().rev() {
                if let Ok(pattern) = item.get_pattern::<UIExpandCollapsePattern>() {
                    let _ = pattern.collapse();
                }
            }
        };
        let mut opened: Vec<UIElement> = Vec::new();
        let mut seen: Vec<Vec<i32>> = Vec::new();
        for (index, wanted) in path.iter().enumerate() {
            let items = self.menu_items_under(&container, stepped);
            let names: Vec<String> = items.iter().map(|item| item.get_name().unwrap_or_default()).collect();
            let Some(at) = names.iter().position(|name| menu_matches(name, wanted)) else {
                close(&opened);
                return Err(menu_missing(wanted, index.checked_sub(1).map(|parent| path[parent].as_str()), &names));
            };
            let item = items[at].clone();
            if !item.is_enabled().unwrap_or(true) {
                close(&opened);
                return Err(DesktopError::new(format!(
                    "\"{}\" is disabled right now — nothing was chosen",
                    names[at]
                )));
            }
            if index + 1 == path.len() {
                let chosen = if let Ok(invoke) = item.get_pattern::<UIInvokePattern>() {
                    Self::invoke(&item, window, invoke).map(|answer| answer.is_ok())
                } else if let Ok(toggle) = item.get_pattern::<UITogglePattern>() {
                    act_on(window, move || toggle.toggle().is_ok())
                } else if let Ok(pattern) = item.get_pattern::<UIExpandCollapsePattern>() {
                    act_on(window, move || pattern.expand().is_ok())
                } else {
                    Some(false)
                };
                return match chosen {
                    Some(true) => Ok(format!("chose {}", menu_trail(path))),
                    // A command that opens a dialog, as most ending in … do.
                    None => Ok(format!("chose {}{STILL_BUSY}", menu_trail(path))),
                    Some(false) => {
                        close(&opened);
                        Err(DesktopError::new(format!("\"{}\" could not be chosen", names[at])))
                    }
                };
            }
            let expanded = item.get_pattern::<UIExpandCollapsePattern>().and_then(|pattern| pattern.expand()).is_ok()
                || item.get_pattern::<UIInvokePattern>().and_then(|pattern| pattern.invoke()).is_ok();
            if !expanded {
                close(&opened);
                return Err(DesktopError::new(format!("\"{}\" did not open its menu", names[at])));
            }
            opened.push(item.clone());
            if let Ok(id) = container.get_runtime_id() {
                seen.push(id);
            }
            container = match self.submenu_of(&item, pid, &names[at], &seen, stepped) {
                Some(menu) => menu,
                None => {
                    close(&opened);
                    return Err(DesktopError::new(format!("\"{}\" opened no menu that could be read", names[at])));
                }
            };
        }
        Err(DesktopError::new("path is empty"))
    }

    fn type_text(&mut self, text: &str, element: Option<u32>) -> Result<String> {
        // Remote control types into whatever the viewer has focused: they
        // just clicked there, and nobody else is at this keyboard.
        if identity::remote_control() {
            let mut named = None;
            if let Some(id) = element
                && let Target::Element { element: target, .. } = self.resolve(id)?
            {
                if Self::refuses_secure_input(&target) {
                    let _ = target.set_focus();
                    return Ok(super::secure_field_handback(id));
                }
                let _ = target.set_focus();
                named = Some(target);
            }
            let field = named.or_else(|| self.typing_field());
            let before = field.as_ref().and_then(read_field);
            send_inputs(&text_inputs(text))?;
            let check = await_typed(field.as_ref(), text, before.as_deref(), typing_settle(text));
            return Ok(typed::describe_typed(text.chars().count(), "", &check));
        }

        // Keystrokes only reach the foreground window, and that is usually the
        // one the user is typing in. So: wait for a pause in their typing,
        // bring the target forward, type in one uninterrupted burst, and hand
        // the foreground straight back.
        super::user_keys::wait_for_pause();
        let previous = unsafe { GetForegroundWindow() };
        let mut window = self.input_window.map(|raw| HWND(raw as *mut _));
        // The element the agent named is the field to check, not whatever
        // ends up focused: keys that land in another window must not read as
        // having reached it.
        let mut named = None;
        if let Some(id) = element {
            match self.resolve(id)? {
                // OCR text has no focus to take: click it, as a person would.
                ocr @ Target::Ocr { .. } => {
                    let (x, y) = self.target_point(id, &ocr)?;
                    self.click(Point::Screen(x, y), 1)?;
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    window = self.input_window.map(|raw| HWND(raw as *mut _));
                }
                Target::Element { element: target, window: owner, minimized } => {
                    // Focusing a control in a window behind the user's can
                    // bring that window forward on its own.
                    if owner != previous && !minimized {
                        crate::policy::check_foreground("type into a window that is not in front, which has to be brought forward for the keystrokes")?;
                    }
                    if Self::refuses_secure_input(&target) {
                        let _ = target.set_focus();
                        return Ok(super::secure_field_handback(id));
                    }
                    // Keystrokes go to the foreground window, which a
                    // minimized one is not.
                    if minimized {
                        return Err(outline::minimized_error(id));
                    }
                    target
                        .set_focus()
                        .map_err(|error| DesktopError::new(format!("could not focus e{id}: {error}")))?;
                    self.input_window = Some(owner.0 as isize);
                    window = Some(owner);
                    named = Some(target);
                }
            }
        }
        let lent = self.borrow_foreground(window, previous)?;
        let receiving = unsafe { GetForegroundWindow() };
        // Where the keys will land, read before and after: the system taking
        // the keystrokes is not the app having handled them (#47).
        let field = named.or_else(|| self.typing_field());
        let before = field.as_ref().and_then(read_field);
        let inputs = text_inputs(text);
        let mark = super::user_keys::agent_keys_mark();
        let sent = send_inputs(&inputs);
        // Keep the target in front until every key has been routed (the tail
        // of a burst still being routed would go to the user's window), then
        // until its field holds the text: an app that loses the foreground
        // can drop keys it has not handled yet.
        let check = match &sent {
            Ok(()) => {
                if let Some(mark) = mark {
                    let limit = std::time::Duration::from_millis((500 + inputs.len() as u64 * 2).min(5000));
                    super::user_keys::wait_routed(mark, inputs.len() as u64, limit);
                }
                await_typed(field.as_ref(), text, before.as_deref(), typing_settle(text))
            }
            Err(_) => typed::TypedCheck::Unverified("not sent"),
        };
        if let Some(lent) = lent {
            // await_typed already waited out the settle, or saw the text arrive.
            self.give_foreground_back(lent);
        }
        sent?;
        Ok(typed::describe_typed(text.chars().count(), &describe_window(receiving), &check))
    }

    fn press_key(&mut self, key: &str, modifiers: &[String]) -> Result<String> {
        let plan = key_plan(key, modifiers, layout_vk)?;
        let receiving = if identity::remote_control() {
            send_key_plan(&plan)?;
            unsafe { GetForegroundWindow() }
        } else {
            super::user_keys::wait_for_pause();
            let previous = unsafe { GetForegroundWindow() };
            let lent = self.borrow_foreground(self.input_window.map(|raw| HWND(raw as *mut _)), previous)?;
            let receiving = unsafe { GetForegroundWindow() };
            let sent = send_key_plan(&plan);
            if let Some(lent) = lent {
                // Let the key land before the user's window is in front again.
                std::thread::sleep(std::time::Duration::from_millis(40));
                self.give_foreground_back(lent);
            }
            sent?;
            receiving
        };
        let combo = if modifiers.is_empty() { key.to_string() } else { format!("{}+{key}", modifiers.join("+")) };
        Ok(format!("pressed {combo} in {}", describe_window(receiving)))
    }

    fn scroll(
        &mut self,
        direction: ScrollDirection,
        amount: i32,
        element: Option<u32>,
    ) -> Result<String> {
        let (horizontal, vertical) = direction.deltas(amount);
        let label = format!("scrolled {direction:?} by {amount}").to_lowercase();
        if let Some(id) = element {
            let resolved = self.resolve(id)?;
            let point = self.target_point(id, &resolved);
            if let Ok((x, y)) = point {
                AgentCursor::shared().show(x, y);
            }
            // Neither of these touches the user's cursor: the control's own
            // ScrollPattern first (which works in a minimized window too), then
            // wheel messages posted to its window.
            if !identity::remote_control() {
                if let Target::Element { element: target, .. } = &resolved
                    && self.uia_scroll(target, horizontal, vertical)
                {
                    return Ok(format!("{label} in background (UI Automation)"));
                }
                if let Ok((x, y)) = point
                    && Self::post_wheel_with(x, y, horizontal, vertical, Mods::default())
                {
                    return Ok(format!("{label} in background"));
                }
            }
            // Last resort: the wheel goes to whatever is under the real
            // pointer, so the pointer has to move there.
            let (x, y) = point?;
            Self::jump_cursor(x, y)?;
            Self::scroll_wheel(horizontal, vertical)?;
            return Ok(format!("{label} via cursor"));
        }
        // No element: scroll whatever is under the pointer where it already is.
        Self::scroll_wheel(horizontal, vertical)?;
        Ok(format!("{label} at the pointer"))
    }

    fn set_value(&mut self, element: u32, value: &str) -> Result<String> {
        let Target::Element { element: target, window, .. } = self.resolve(element)? else {
            return Err(outline::ocr_id_error(element));
        };
        if Self::refuses_secure_input(&target) {
            let _ = target.set_focus();
            return Ok(super::secure_field_handback(element));
        }
        let pattern = target.get_pattern::<UIValuePattern>().map_err(|_| {
            DesktopError::new(format!(
                "e{element} does not accept a value directly — click it and use type_text"
            ))
        })?;
        let text = value.to_string();
        let answer = act_on(window, move || pattern.set_value(&text))
            .transpose()
            .map_err(|error| DesktopError::new(format!("could not set e{element}: {error}")))?;
        Ok(format!("set e{element} to \"{}\"{}", truncate(value, 80), if answer.is_some() { "" } else { STILL_BUSY }))
    }

    fn select_text(&mut self, element: u32, start: usize, length: Option<usize>) -> Result<String> {
        let Target::Element { element: target, window, .. } = self.resolve(element)? else {
            return Err(outline::ocr_id_error(element));
        };
        let pattern = target.get_pattern::<UITextPattern>().map_err(|_| {
            DesktopError::new(format!("e{element} does not expose selectable text"))
        })?;
        // type_text that replaces the selection has to reach this window.
        self.input_window = Some(window.0 as isize);
        let document = pattern
            .get_document_range()
            .map_err(|error| DesktopError::new(format!("could not read e{element}: {error}")))?;
        let text = document.get_text(-1).map_err(|error| {
            DesktopError::new(format!("could not read e{element}: {error}"))
        })?;
        let total = text.chars().count();
        let start = start.min(total);
        let end = length.map_or(total, |count| start.saturating_add(count).min(total));

        let range = document.clone();
        range
            .move_endpoint_by_unit(
                uiautomation::types::TextPatternRangeEndpoint::Start,
                uiautomation::types::TextUnit::Character,
                start as i32,
            )
            .and_then(|_| {
                range.move_endpoint_by_unit(
                    uiautomation::types::TextPatternRangeEndpoint::End,
                    uiautomation::types::TextUnit::Character,
                    -((total - end) as i32),
                )
            })
            .and_then(|_| range.select())
            .map_err(|error| DesktopError::new(format!("could not select in e{element}: {error}")))?;
        Ok(format!("selected {} characters in e{element}", end - start))
    }
}

/// Real pointer and keyboard input with no UI Automation, for the secure
/// desktop helper (secure_desktop.rs): UIA cannot reach the Winlogon desktop,
/// and a remote viewer aims at pixels anyway.
pub(crate) mod raw {
    use super::*;

    pub(crate) fn hover(x: f64, y: f64) -> Result<String> {
        check_display_point(x, y)?;
        WindowsDesktop::jump_cursor(x, y)?;
        Ok(format!("hovering at ({x:.0}, {y:.0})"))
    }

    pub(crate) fn click(x: f64, y: f64, count: u32, right: bool) -> Result<String> {
        check_display_point(x, y)?;
        WindowsDesktop::jump_cursor(x, y)?;
        let (down, up) = if right {
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        } else {
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        };
        for _ in 0..count.max(1) {
            WindowsDesktop::mouse_button(down)?;
            WindowsDesktop::mouse_button(up)?;
        }
        Ok(format!("{} at ({x:.0}, {y:.0})", if right { "right-clicked" } else { "clicked" }))
    }

    pub(crate) fn drag(from: (f64, f64), to: (f64, f64)) -> Result<String> {
        check_display_point(from.0, from.1)?;
        check_display_point(to.0, to.1)?;
        WindowsDesktop::cursor_drag(from, to)?;
        Ok(format!("dragged ({:.0}, {:.0}) → ({:.0}, {:.0})", from.0, from.1, to.0, to.1))
    }

    pub(crate) fn scroll(at: Option<(f64, f64)>, direction: ScrollDirection, amount: i32) -> Result<String> {
        if let Some((x, y)) = at {
            check_display_point(x, y)?;
            WindowsDesktop::jump_cursor(x, y)?;
        }
        let (horizontal, vertical) = direction.deltas(amount);
        WindowsDesktop::scroll_wheel(horizontal, vertical)?;
        Ok(format!("scrolled {direction:?} by {amount}").to_lowercase())
    }

    pub(crate) fn press_key(key: &str, modifiers: &[String]) -> Result<String> {
        send_key_plan(&key_plan(key, modifiers, layout_vk)?)?;
        Ok(if modifiers.is_empty() { format!("pressed {key}") } else { format!("pressed {}+{key}", modifiers.join("+")) })
    }

    pub(crate) fn type_text(text: &str) -> Result<String> {
        send_inputs(&text_inputs(text))?;
        Ok(format!("typed {} characters", text.chars().count()))
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyPlan, Stroke, is_app_control, key_plan, on_display, point_in_rect, scale_point, text_inputs};
    use windows::Win32::Foundation::{POINT, RECT};

    // #32: the Docs input parked far above its window is not a click target.
    #[test]
    fn a_centre_outside_the_window_or_every_display_is_not_clickable() {
        let window = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        assert!(point_in_rect(592.0, 400.0, &window));
        assert!(!point_in_rect(592.0, -9850.0, &window));
        assert!(!point_in_rect(1920.0, 10.0, &window), "the right edge is outside");
        assert!(!on_display(592.0, -9850.0));
    }

    // #31: a DPI-unaware window at 125% reads physical (600, 550) as (480, 440).
    #[test]
    fn posted_points_follow_the_target_windows_dpi() {
        let scaled = scale_point(POINT { x: 600, y: 550 }, 96, 120);
        assert_eq!((scaled.x, scaled.y), (480, 440));
        let same = scale_point(POINT { x: 600, y: 550 }, 120, 120);
        assert_eq!((same.x, same.y), (600, 550), "a per-monitor aware window takes physical pixels");
        let unknown = scale_point(POINT { x: 7, y: 9 }, 0, 120);
        assert_eq!((unknown.x, unknown.y), (7, 9));
    }

    #[test]
    fn text_inputs_are_literal_and_break_lines_with_return() {
        let keys: Vec<(u16, u16, bool)> = text_inputs("f(x){}\r\nok\tz")
            .iter()
            .map(|input| {
                let ki = unsafe { input.Anonymous.ki };
                (ki.wVk.0, ki.wScan, ki.dwFlags.0 & 0x0004 != 0)
            })
            .collect();
        // Braces and parentheses go out as themselves, not as key markup.
        let typed: String = keys
            .iter()
            .filter(|(vk, _, unicode)| *unicode && *vk == 0)
            .step_by(2)
            .map(|(_, unit, _)| char::from_u32(u32::from(*unit)).unwrap())
            .collect();
        assert_eq!(typed, "f(x){}okz");
        // "\r\n" is a single Return, and the tab is the Tab key.
        let named: Vec<u16> = keys.iter().filter(|(vk, ..)| *vk != 0).map(|(vk, ..)| *vk).collect();
        assert_eq!(named, vec![0x0D, 0x0D, 0x09, 0x09]);
        assert_eq!(keys.len(), 2 * 9 + 4);
    }

    /// A US layout stand-in so the tests do not depend on the machine's layout.
    fn us(character: char) -> Option<(u16, Vec<u16>)> {
        match character {
            'a'..='z' => Some((character.to_ascii_uppercase() as u16, vec![])),
            'A'..='Z' => Some((character as u16, vec![0x10])),
            '{' => Some((0xDB, vec![0x10])),
            '(' => Some((0x39, vec![0x10])),
            '/' => Some((0xBF, vec![])),
            ',' => Some((0xBC, vec![])),
            _ => None,
        }
    }

    fn plan(key: &str, modifiers: &[&str]) -> KeyPlan {
        let modifiers: Vec<String> = modifiers.iter().map(|m| m.to_string()).collect();
        key_plan(key, &modifiers, us).unwrap()
    }

    #[test]
    fn cmd_is_translated_to_the_windows_key() {
        // Models trained on macOS send cmd constantly; refusing it would make
        // every save and copy fail on Windows.
        assert_eq!(plan("s", &["cmd"]).modifiers, vec![0x5B]);
        assert_eq!(plan("s", &["ctrl"]).modifiers, vec![0x11]);
        assert_eq!(plan("s", &["ctrl"]).stroke, Stroke::Vk { vk: 'S' as u16, extended: false });
    }

    #[test]
    fn navigation_keys_are_virtual_keys_not_text() {
        assert_eq!(plan("pageup", &[]).stroke, Stroke::Vk { vk: 0x21, extended: true });
        assert_eq!(plan("pagedown", &[]).stroke, Stroke::Vk { vk: 0x22, extended: true });
        assert_eq!(plan("home", &[]).stroke, Stroke::Vk { vk: 0x24, extended: true });
        assert_eq!(plan("end", &[]).stroke, Stroke::Vk { vk: 0x23, extended: true });
        assert_eq!(plan("forwarddelete", &[]).stroke, Stroke::Vk { vk: 0x2E, extended: true });
        assert_eq!(plan("return", &[]).stroke, Stroke::Vk { vk: 0x0D, extended: false });
        assert_eq!(plan("Escape", &[]).stroke, Stroke::Vk { vk: 0x1B, extended: false });
    }

    #[test]
    fn function_and_numpad_keys_map_to_their_virtual_keys() {
        assert_eq!(plan("f1", &[]).stroke, Stroke::Vk { vk: 0x70, extended: false });
        assert_eq!(plan("F12", &[]).stroke, Stroke::Vk { vk: 0x7B, extended: false });
        assert_eq!(plan("f20", &[]).stroke, Stroke::Vk { vk: 0x83, extended: false });
        assert_eq!(plan("numpad0", &[]).stroke, Stroke::Vk { vk: 0x60, extended: false });
        assert_eq!(plan("numpadenter", &[]).stroke, Stroke::Vk { vk: 0x0D, extended: true });
        assert!(key_plan("numpadequals", &[], us).is_err());
    }

    #[test]
    fn key_syntax_characters_are_sent_as_keys() {
        // `{` and `(` were markup in the old key-sequence syntax.
        let brace = plan("{", &[]);
        assert_eq!(brace.stroke, Stroke::Vk { vk: 0xDB, extended: false });
        assert_eq!(brace.modifiers, vec![0x10]);
        assert_eq!(plan("(", &["ctrl"]).modifiers, vec![0x11, 0x10]);
        assert_eq!(plan("comma", &[]).stroke, Stroke::Vk { vk: 0xBC, extended: false });
    }

    #[test]
    fn a_chord_uses_the_unshifted_letter() {
        let chord = plan("S", &["ctrl"]);
        assert_eq!(chord.modifiers, vec![0x11]);
        // Without modifiers the capital is typed with shift.
        assert_eq!(plan("S", &[]).modifiers, vec![0x10]);
    }

    #[test]
    fn characters_off_the_layout_fall_back_to_unicode_only_without_modifiers() {
        assert_eq!(plan("é", &[]).stroke, Stroke::Unicode('é'));
        assert!(key_plan("é", &["ctrl".to_string()], us).is_err());
    }

    #[test]
    fn fn_modifier_is_dropped_rather_than_breaking_the_chord() {
        assert_eq!(plan("c", &["fn", "ctrl"]).modifiers, vec![0x11]);
    }

    #[test]
    fn unrecognized_modifiers_and_keys_are_rejected() {
        let error = key_plan("c", &["ctl".to_string()], us).unwrap_err();
        assert!(error.0.contains("unsupported modifier"));
        assert!(error.0.contains("ctl"));
        assert!(key_plan("pagedwn", &[], us).is_err());
    }

    #[test]
    fn only_labelled_enabled_controls_keep_ocr_away() {
        assert!(is_app_control("Button", "Play", true));
        // Unlabelled buttons and disabled ones say nothing about the app.
        assert!(!is_app_control("Button", "  ", true));
        assert!(!is_app_control("Button", "Play", false));
        // Text inputs need no label.
        assert!(is_app_control("Edit", "", true));
        // Static text, groups and panes are not controls.
        assert!(!is_app_control("Text", "Now playing", true));
        assert!(!is_app_control("Group", "Sidebar", true));
        assert!(!is_app_control("Pane", "Main", true));
    }
}
