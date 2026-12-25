//! Linux backend: AT-SPI for the accessibility tree, XTEST for synthetic input.
//!
//! Two caveats shape this file, and both are reported to the model rather than
//! hidden:
//!
//! * AT-SPI is opt-in. Toolkits expose a tree only when accessibility is
//!   enabled, so an app can be running and still have nothing to read.
//! * Wayland refuses synthetic input by design. XTEST reaches X11 and XWayland
//!   clients; a native Wayland client will ignore it, so we say so instead of
//!   silently doing nothing.

use std::collections::HashMap;
use std::future::Future;
use std::task::Poll;
use std::time::Duration;

use atspi::proxy::accessible::AccessibleProxy;
use atspi::{CoordType, Role, State};
use futures_lite::future::{poll_fn, zip};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, GetKeyboardMappingReply,
    InputFocus, Keycode, StackMode,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use xcap::Window;

use super::{Button, Desktop, DesktopError, ElementAction, InputAt, Mods, NOT_RESPONDING, Point, Result, ScrollDirection, StateOptions, format_app_list};
use crate::desktop_extra::{count_suffix, describe_extras, menu_matches, menu_missing, menu_trail, unsupported_action};
use super::agent_cursor::AgentCursor;
use super::linux_rows::{self, Look, Looker, Place, Rect, View};
use super::outline::{self, Bounds, Fingerprint, OcrMode, truncate};
use crate::apps;
use crate::keys::{Key, Named};
use super::linux_bus::{self, Bus, Greeting, block_on};

/// X11 button numbers.
const BUTTON_LEFT: u8 = 1;
const BUTTON_MIDDLE: u8 = 2;
const BUTTON_RIGHT: u8 = 3;
const BUTTON_SCROLL_UP: u8 = 4;
const BUTTON_SCROLL_DOWN: u8 = 5;
const BUTTON_SCROLL_LEFT: u8 = 6;
const BUTTON_SCROLL_RIGHT: u8 = 7;

/// How long a pointer rests on its target before a button press.
const POINTER_SETTLE: std::time::Duration = std::time::Duration::from_millis(20);

/// Where an element lives on the AT-SPI bus. Proxies borrow their connection,
/// so the registry stores addresses and rebuilds a proxy on demand.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ElementRef {
    bus: String,
    path: String,
}

pub struct LinuxDesktop {
    accessibility: Option<Bus>,
    x11: Option<(RustConnection, usize)>,
    /// Elements from the latest `get_app_state`, with what each was when listed.
    registry: HashMap<u32, (ElementRef, Fingerprint)>,
    /// The app they belong to (`Desktop::snapshot_app`).
    snapshot_app: Option<(u32, String)>,
    /// Apps that have not answered since they were asked their name, by bus name.
    silent: HashMap<String, Greeting>,
    /// How long an app a call is about may take to answer at all.
    patience: Duration,
}

/// What visiting one node of the tree came to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    /// Listed with its subtree. `header` marks a table's own headers, which
    /// stay put while its rows scroll, and `blank` an unnamed, empty panel:
    /// Qt puts one first, in the corner between the headers.
    Listed { header: bool, blank: bool },
    /// Left out as off screen, with its subtree.
    Skipped { header: bool, window: Option<Rect>, screen: Option<Rect> },
    /// Unreadable, or past a limit.
    Nothing,
}

/// Lists with more children than this are read one child at a time, as far as
/// needed: asked for all of them, an app creates an object for every row.
const WHOLE_LIST: usize = 256;
/// More than this are never asked for at once. Most toolkits refuse, and
/// LibreOffice tries: its sheets have 2^31 children.
const MOST_CHILDREN: usize = 65_536;
/// How many children to fetch at once from such a list.
const CHILD_BATCH: usize = 32;
/// How many rows must be left to look for the visible ones, not read them all.
const SEARCH_FROM: usize = 32;

/// Tables with more columns than this list one visible row. The cells of a
/// spreadsheet's other rows are 16,384 children apart, and there are enough of
/// them in view to leave no room for the rest of the window.
const WIDE_TABLE: usize = 64;

/// Containers whose children come in order down the view.
fn is_ordered(role: Role) -> bool {
    matches!(role, Role::List | Role::ListBox | Role::Table | Role::Tree | Role::TreeTable)
}

fn is_row(role: Role) -> bool {
    matches!(role, Role::ListItem | Role::TreeItem | Role::TableRow | Role::TableCell)
}

fn is_header(role: Role) -> bool {
    matches!(role, Role::ColumnHeader | Role::RowHeader | Role::TableColumnHeader | Role::TableRowHeader)
}

fn floats(role: Role) -> bool {
    matches!(
        role,
        Role::Menu | Role::PopupMenu | Role::Dialog | Role::Alert | Role::FileChooser | Role::Window | Role::ToolTip
    )
}

fn to_ref(object: &atspi::ObjectRefOwned) -> ElementRef {
    ElementRef {
        bus: object.name().map(|name| name.to_string()).unwrap_or_default(),
        path: object.path().to_string(),
    }
}

/// Await every future at once, so their requests share a round trip.
async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut slots: Vec<_> = futures.into_iter().map(|future| (Box::pin(future), None)).collect();
    poll_fn(move |context| {
        let mut waiting = false;
        for (future, output) in slots.iter_mut().filter(|(_, output)| output.is_none()) {
            match future.as_mut().poll(context) {
                Poll::Ready(value) => *output = Some(value),
                Poll::Pending => waiting = true,
            }
        }
        if waiting {
            return Poll::Pending;
        }
        Poll::Ready(slots.iter_mut().filter_map(|(_, output)| output.take()).collect())
    })
    .await
}

/// The children of one element: the whole list, or a long list's children as
/// they are asked for.
struct Children {
    list: Option<Vec<ElementRef>>,
    total: usize,
    fetched: HashMap<usize, ElementRef>,
    /// Children a search has read, for the walk to list.
    nodes: HashMap<usize, Node>,
}

/// What one element read as.
struct Node {
    name: String,
    role: Role,
    count: Option<usize>,
    /// `None` when the app refused, or for a long list to read by index.
    children: Option<Vec<ElementRef>>,
    state: Option<atspi::StateSet>,
    window: Option<Rect>,
    screen: Option<Rect>,
}

impl Node {
    fn unwrap(mut self) -> Self {
        self.window = self.window.map(linux_rows::unwrap);
        self.screen = self.screen.map(linux_rows::unwrap);
        self
    }

    /// Whether a child of a list shows, by the same rule as `walk`.
    fn look(&self, view: &View, clip: Option<Bounds>) -> Look {
        if is_header(self.role) {
            return Look::Header;
        }
        if self.role == Role::Invalid && self.state.is_none() {
            return Look::Hidden(Place::Unknown);
        }
        let not_showing = self.state.is_some_and(|state| !state.contains(State::Showing));
        if outline::is_off_screen(self.window.map(to_bounds), clip, not_showing, floats(self.role), is_row(self.role)) {
            Look::Hidden(view.place(self.window, self.screen))
        } else {
            Look::Visible
        }
    }
}

fn to_bounds((x, y, width, height): Rect) -> Bounds {
    Bounds::new(f64::from(x), f64::from(y), f64::from(width), f64::from(height))
}

/// Running totals of one `get_app_state` walk.
struct Walk {
    options: StateOptions,
    next_id: u32,
    /// Nodes inspected, which is what `max_elements` caps: every one costs
    /// D-Bus round trips whether or not it prints.
    visited: usize,
    rows: Vec<String>,
    /// Subtree roots left out as off screen.
    skipped: usize,
    /// Collect modal dialogs (first pass only), with the depth each was at.
    find_dialogs: bool,
    dialogs: Vec<(ElementRef, usize)>,
    /// The app's top-level windows (depth 1), dialogs included.
    frames: usize,
    /// The last printed table cell: its line, its row's top and height, and
    /// the names already on that line, so the rest of its row joins it.
    cell_row: Option<(usize, i32, i32, Vec<String>)>,
    /// Inside a GTK3 viewport that says it is not showing, where positions
    /// wrap around (`linux_rows::unwrap`).
    wraps: bool,
    /// Children that searches may still look at, over the whole read. These
    /// come on top of `visited`: most are never listed. By default enough for
    /// 50 rows of a table just short of `WIDE_TABLE`.
    looks: usize,
}

impl Children {
    fn get(&self, index: usize) -> Option<ElementRef> {
        self.list.as_ref().map_or_else(|| self.fetched.get(&index), |list| list.get(index)).cloned()
    }
}

impl Walk {
    fn new(options: StateOptions, find_dialogs: bool) -> Self {
        Self { options, next_id: 0, visited: 0, rows: Vec::new(), skipped: 0, find_dialogs, dialogs: Vec::new(), frames: 0, cell_row: None, wraps: false, looks: (options.max_elements * 4).max(512) }
    }

    /// A modal dialog blocks something only when there is something behind
    /// it: a dialog inside a window, or one of several top-level windows. A
    /// dialog that is the app's only window (zenity, a GTK prompt) is the app.
    fn blocking_dialogs(&mut self) -> Vec<ElementRef> {
        let top_level = self.dialogs.iter().filter(|(_, depth)| *depth == 1).count();
        let blocks = self.dialogs.iter().any(|(_, depth)| *depth > 1) || self.frames > top_level;
        let dialogs = std::mem::take(&mut self.dialogs);
        if blocks { dialogs.into_iter().map(|(dialog, _)| dialog).collect() } else { Vec::new() }
    }
}

impl LinuxDesktop {
    pub fn new() -> Result<Self> {
        // Neither half is fatal on its own: a session with no a11y bus can still
        // click by coordinate, and a session with no X11 can still read a tree.
        // AT-SPI starts unset and is retried lazily — a bus that appears after
        // process start must not leave accessibility permanently disabled.
        let x11 = x11rb::connect(None).ok();
        Ok(Self {
            accessibility: None,
            x11,
            registry: HashMap::new(),
            snapshot_app: None,
            silent: HashMap::new(),
            patience: linux_bus::PATIENCE,
        })
    }

    fn ensure_accessibility(&mut self) {
        if self.accessibility.as_ref().is_none_or(Bus::gave_up) {
            self.silent.clear();
            self.accessibility = Bus::connect().ok();
        }
    }

    /// The bus, or why there is none: that includes an app that went silent
    /// during this call, so this also tells after a failure what caused it.
    fn bus(&self) -> Result<&Bus> {
        let bus = self.accessibility.as_ref().ok_or_else(|| {
            DesktopError::new(
                "no AT-SPI bus on this session — start at-spi2-core (and set \
                 GTK_MODULES=gail:atk-bridge for GTK apps) to read accessibility trees; \
                 screenshot and coordinate clicks still work",
            )
        })?;
        if bus.gave_up() {
            return Err(DesktopError::new(format!(
                "the app {NOT_RESPONDING} — it answered nothing for {} s. What it was asked to do may \
                 still happen, so read it again before repeating an action",
                linux_bus::SILENCE.as_secs()
            )));
        }
        Ok(bus)
    }

    /// `message`, unless the failure is that the app stopped answering.
    fn failed(&self, message: String) -> DesktopError {
        self.bus().err().unwrap_or_else(|| DesktopError::new(message))
    }

    fn x11(&self) -> Result<&(RustConnection, usize)> {
        self.x11.as_ref().ok_or_else(|| {
            DesktopError::new(
                "no X11 display — synthetic input needs X11 or XWayland (native Wayland \
                 refuses it by design). Set DISPLAY, or interact through the app's own UI",
            )
        })
    }

    /// Build a proxy for an element; `failed` leads the error when it cannot be.
    ///
    /// No property cache: a cached proxy subscribes to PropertiesChanged
    /// and fetches every property when it is built, two extra bus round
    /// trips per element for the one property (Name) a read wants.
    fn build_proxy<'a, P: From<zbus::Proxy<'a>>>(
        &self,
        builder: zbus::proxy::Builder<'a, P>,
        element: &ElementRef,
        failed: &str,
    ) -> Result<P> {
        block_on(
            builder
                .destination(element.bus.clone())
                .and_then(|builder| builder.path(element.path.clone()))
                .map_err(|error| DesktopError::new(format!("bad element address: {error}")))?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .map_err(|error| DesktopError::new(format!("{failed}: {error}")))
    }

    fn proxy<'a>(&'a self, element: &ElementRef) -> Result<AccessibleProxy<'a>> {
        self.build_proxy(AccessibleProxy::builder(self.bus()?.connection()), element, "element is gone")
    }

    /// Resolve an id, rechecking that the element is still what was listed:
    /// acting on whatever now sits at a stale path is worse than failing.
    fn element(&self, id: u32) -> Result<ElementRef> {
        let (reference, recorded) = self.registry.get(&id).cloned().ok_or_else(|| {
            DesktopError::new(format!(
                "element e{id} is not in the current snapshot — call get_app_state again, ids are per-snapshot"
            ))
        })?;
        let current = match self.proxy(&reference) {
            Ok(proxy) => linux_bus::within(self.patience, async {
                let role = proxy.get_role().await.ok().filter(|role| *role != Role::Invalid)?;
                let name = proxy.name().await.ok()?;
                Some(Fingerprint { role: format!("{role:?}"), name })
            })
            .ok_or_else(|| self.not_responding(&format!("the app with e{id}")))?,
            Err(_) => None,
        };
        outline::check_fresh(id, &recorded, current.as_ref())?;
        Ok(reference)
    }

    /// A Component proxy for an element, built without a bus round trip.
    fn component(&self, element: &ElementRef) -> Option<atspi::proxy::component::ComponentProxy<'_>> {
        self.build_proxy(
            atspi::proxy::component::ComponentProxy::builder(self.bus().ok()?.connection()),
            element,
            "element has no geometry",
        ).ok()
    }

    /// Screen rectangle centre of an element, via the Component interface.
    fn center(&self, element: &ElementRef) -> Result<(f64, f64)> {
        let component = self.build_proxy(
            atspi::proxy::component::ComponentProxy::builder(self.bus()?.connection()),
            element,
            "element has no geometry",
        )?;

        let extents = block_on(component.get_extents(atspi::CoordType::Screen))
            .map_err(|error| DesktopError::new(format!("could not read bounds: {error}")))?;
        if extents.2 <= 0 || extents.3 <= 0 {
            return Err(DesktopError::new(
                "element is not visible on screen — scroll it into view first",
            ));
        }
        Ok((
            f64::from(extents.0) + f64::from(extents.2) / 2.0,
            f64::from(extents.1) + f64::from(extents.3) / 2.0,
        ))
    }

    /// Write text straight into an element through AT-SPI.
    ///
    /// Preferred over XTEST wherever it works: synthetic keys go to whatever
    /// currently holds X11 focus, which under a compositor is not reliably the
    /// element we were asked to type into. This addresses the element directly.
    fn insert_text(&self, element: &ElementRef, text: &str, replace: bool) -> Result<()> {
        let editable = self.build_proxy(
            atspi::proxy::editable_text::EditableTextProxy::builder(self.bus()?.connection()),
            element,
            "element is not editable",
        )?;

        if replace {
            return match block_on(editable.set_text_contents(text)) {
                Ok(true) => Ok(()),
                Ok(false) => Err(DesktopError::new("the element refused the new contents")),
                Err(error) => Err(self.failed(format!("write failed: {error}"))),
            };
        }

        // Append at the caret when AT-SPI exposes it. If caret_offset fails,
        // append at the end (character_count) rather than silently prepending
        // at 0. If that also fails, propagate the error so type_text can use
        // the focus+keystroke path (which refuses unsafe Wayland clicks).
        let caret = match self.caret_offset(element) {
            Ok(offset) => offset,
            Err(_) => self.character_count(element)?,
        };
        match block_on(editable.insert_text(caret, text, text.chars().count() as i32)) {
            Ok(true) => Ok(()),
            Ok(false) => Err(DesktopError::new("the element refused the text")),
            Err(error) => Err(self.failed(format!("write failed: {error}"))),
        }
    }

    fn text_proxy<'a>(
        &'a self,
        element: &ElementRef,
    ) -> Result<atspi::proxy::text::TextProxy<'a>> {
        self.build_proxy(
            atspi::proxy::text::TextProxy::builder(self.bus()?.connection()),
            element,
            "element exposes no text",
        )
    }

    fn caret_offset(&self, element: &ElementRef) -> Result<i32> {
        let text = self.text_proxy(element)?;
        block_on(text.caret_offset())
            .map_err(|error| DesktopError::new(format!("could not read the caret: {error}")))
    }

    fn character_count(&self, element: &ElementRef) -> Result<i32> {
        let text = self.text_proxy(element)?;
        block_on(text.character_count())
            .map_err(|error| DesktopError::new(format!("could not read character count: {error}")))
    }

    /// A password field the agent must not write into (AT-SPI role
    /// `PasswordText`), unless the user opted in.
    fn refuses_secure_input(&self, element: &ElementRef) -> bool {
        !super::secure_field_input_allowed()
            && matches!(
                self.proxy(element).ok().and_then(|proxy| block_on(proxy.get_role()).ok()),
                Some(Role::PasswordText)
            )
    }

    /// Ask the toolkit to focus an element, which also raises its window on most
    /// desktops — the closest portable equivalent to activating an app.
    fn grab_focus(&self, element: &ElementRef) -> Result<bool> {
        let component = self.build_proxy(
            atspi::proxy::component::ComponentProxy::builder(self.bus()?.connection()),
            element,
            "element cannot take focus",
        )?;
        block_on(component.grab_focus())
            .map_err(|error| DesktopError::new(format!("focus refused: {error}")))
    }

    /// Raise and focus a window via EWMH `_NET_ACTIVE_WINDOW` + X11 focus.
    ///
    /// AT-SPI `grab_focus` is enough on many GTK apps, but dialogs (zenity) and
    /// some WMs refuse it. Matching Windows' `SetForegroundWindow`, this asks
    /// the window manager over X11 — which covers X11 and XWayland sessions.
    fn raise_x11_window(&self, pid: u32) -> Result<()> {
        let window_id = largest_window_id_for_pid(pid)?;
        let (connection, screen) = self.x11()?;
        let root = connection.setup().roots[*screen].root;

        // Best-effort restore/raise before the EWMH request — harmless if the
        // window is already mapped and on top.
        if let Ok(cookie) = connection.map_window(window_id) {
            let _ = cookie.check();
        }
        connection
            .configure_window(
                window_id,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .map_err(|error| DesktopError::new(format!("could not raise window: {error}")))?
            .check()
            .map_err(|error| DesktopError::new(format!("could not raise window: {error}")))?;

        let atom = connection
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .map_err(|error| DesktopError::new(format!("could not intern _NET_ACTIVE_WINDOW: {error}")))?
            .reply()
            .map_err(|error| {
                DesktopError::new(format!("could not intern _NET_ACTIVE_WINDOW: {error}"))
            })?
            .atom;
        // data[0]=1 (application), data[1]=CurrentTime, data[2]=0 (no requestor).
        let event = ClientMessageEvent::new(32, window_id, atom, [1u32, 0, 0, 0, 0]);
        connection
            .send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )
            .map_err(|error| {
                DesktopError::new(format!("could not send _NET_ACTIVE_WINDOW: {error}"))
            })?
            .check()
            .map_err(|error| {
                DesktopError::new(format!("could not send _NET_ACTIVE_WINDOW: {error}"))
            })?;

        // EWMH is asynchronous: bspwm must map a window on another desktop
        // before SetInputFocus is legal. Let the WM finish activation first.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            if let Ok(cookie) = connection.get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
                && let Ok(reply) = cookie.reply()
                && reply.value32().and_then(|mut values| values.next()) == Some(window_id)
            {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Nudge for WMs (Openbox under Xvfb) that ignore the client message.
        connection
            .set_input_focus(InputFocus::PARENT, window_id, 0u32)
            .map_err(|error| DesktopError::new(format!("could not set input focus: {error}")))?
            .check()
            .map_err(|error| DesktopError::new(format!("could not set input focus: {error}")))?;
        connection
            .flush()
            .map_err(|error| DesktopError::new(format!("X11 flush failed: {error}")))?;
        Ok(())
    }

    /// The keycodes of held modifier keys, in press order.
    fn mod_keycodes(&self, mods: Mods) -> Result<Vec<Keycode>> {
        let mut codes = Vec::new();
        for (wanted, keysym, name) in [(mods.shift, 0xffe1u32, "Shift"), (mods.ctrl, 0xffe3, "Ctrl"), (mods.alt, 0xffe9, "Alt")] {
            if !wanted {
                continue;
            }
            let (code, _) = self.keycode_for(keysym)?.ok_or_else(|| {
                DesktopError::new(format!("{name} is not on the current keyboard layout"))
            })?;
            codes.push(code);
        }
        Ok(codes)
    }

    fn press_keycodes(&self, codes: &[Keycode]) -> Result<()> {
        for (index, code) in codes.iter().enumerate() {
            if let Err(error) = self.key(*code, true) {
                self.release_keycodes(&codes[..=index]);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Release in reverse order, ignoring failures: a key left down is worse.
    fn release_keycodes(&self, codes: &[Keycode]) {
        for code in codes.iter().rev() {
            let _ = self.key(*code, false);
        }
    }

    /// The children of an element on the bus.
    fn children_of(&self, element: &ElementRef) -> Vec<ElementRef> {
        let Ok(proxy) = self.proxy(element) else { return Vec::new() };
        block_on(proxy.get_children()).unwrap_or_default().iter().map(to_ref).collect()
    }

    fn role_and_name(&self, element: &ElementRef) -> (Role, String) {
        match self.proxy(element) {
            Ok(proxy) => (
                block_on(proxy.get_role()).unwrap_or(Role::Invalid),
                block_on(proxy.name()).unwrap_or_default(),
            ),
            Err(_) => (Role::Invalid, String::new()),
        }
    }

    fn action_proxy(&self, element: &ElementRef) -> Option<atspi::proxy::action::ActionProxy<'_>> {
        self.build_proxy(
            atspi::proxy::action::ActionProxy::builder(self.bus().ok()?.connection()),
            element,
            "element exposes no actions",
        ).ok()
    }

    fn value_proxy(&self, element: &ElementRef) -> Option<atspi::proxy::value::ValueProxy<'_>> {
        self.build_proxy(
            atspi::proxy::value::ValueProxy::builder(self.bus().ok()?.connection()),
            element,
            "element has no value",
        ).ok()
    }

    /// The element's AT-SPI action names, lower case.
    fn action_names(&self, element: &ElementRef) -> Vec<String> {
        self.action_proxy(element)
            .and_then(|proxy| block_on(proxy.get_actions()).ok())
            .map(|actions| actions.into_iter().map(|action| action.name.to_lowercase()).collect())
            .unwrap_or_default()
    }

    /// Run the first AT-SPI action whose name `pick` accepts.
    fn run_named_action(&self, element: &ElementRef, pick: impl Fn(&str) -> bool) -> Option<Result<()>> {
        let names = self.action_names(element);
        let index = names.iter().position(|name| pick(name))?;
        let proxy = self.action_proxy(element)?;
        Some(match block_on(proxy.do_action(index as i32)) {
            Ok(true) => Ok(()),
            Ok(false) => Err(DesktopError::new("the element refused the action")),
            Err(error) => Err(self.failed(format!("the action failed: {error}"))),
        })
    }

    /// Select a row or cell through its container's Selection interface (a GTK
    /// tree view selects the row that holds the cell), without any input.
    fn select_in_parent(&self, element: &ElementRef, id: u32) -> Result<String> {
        let proxy = self.proxy(element)?;
        let index = block_on(proxy.get_index_in_parent())
            .map_err(|error| DesktopError::new(format!("could not tell where e{id} sits in its list: {error}")))?;
        let parent = block_on(proxy.parent())
            .map_err(|error| DesktopError::new(format!("e{id} has no parent to select it in: {error}")))?;
        let parent = ElementRef {
            bus: parent.name().map(|name| name.to_string()).unwrap_or_else(|| element.bus.clone()),
            path: parent.path().to_string(),
        };
        let selection = self.build_proxy(
            atspi::proxy::selection::SelectionProxy::builder(self.bus()?.connection()),
            &parent,
            "no Selection interface on its list",
        )?;
        match block_on(selection.select_child(index)) {
            Ok(true) => Ok(format!("selected e{id}")),
            Ok(false) => Err(DesktopError::new(format!("its list refused to select e{id}"))),
            Err(_) => Err(self.failed("no Selection interface on its list".to_string())),
        }
    }

    fn point_coordinates(&self, target: Point) -> Result<(f64, f64)> {
        match target {
            Point::Screen(x, y) => {
                if crate::capture::on_wayland() && !self.focused_app_is_x11_backed() {
                    return Err(DesktopError::new(
                        "screen-coordinate clicks are not supported for native Wayland apps — \
                         focus an X11/XWayland client or use an element id",
                    ));
                }
                Ok((x, y))
            }
            Point::Element(id) => {
                let reference = self.element(id)?;
                // Native Wayland clients report window-relative geometry; XTEST
                // would treat those as absolute screen coords. XWayland/X11 apps
                // still publish real screen extents and appear in `_NET_CLIENT_LIST`.
                if crate::capture::on_wayland() && !self.element_is_x11_backed(&reference) {
                    return Err(DesktopError::new(format!(
                        "e{id} cannot be targeted via coordinates on Wayland — AT-SPI bounds \
                         are window-relative. Use screenshot + absolute screen coordinates, \
                         invoke a single-click action, or activate an X11/XWayland client"
                    )));
                }
                self.center(&reference)
            }
        }
    }

    /// True when the element's screen geometry lies inside an X11/XWayland
    /// window owned by its pid. Native Wayland apps report window-relative
    /// bounds that do not match any X11 window — fail closed in that case.
    fn element_is_x11_backed(&self, element: &ElementRef) -> bool {
        let pid = self.pid_for_bus(&element.bus);
        if pid == 0 {
            return false;
        }
        let Ok((x, y)) = self.center(element) else {
            return false;
        };
        point_in_x11_window_for_pid(pid, x, y)
    }

    /// True when the frontmost app owns an X11/XWayland window, so XTEST can
    /// reach it even on a Wayland session.
    fn focused_app_is_x11_backed(&self) -> bool {
        let Ok(apps) = apps::list_apps() else {
            return false;
        };
        let Some(focused) = apps.into_iter().find(|app| app.frontmost) else {
            return false;
        };
        focused.pid != 0 && largest_window_id_for_pid(focused.pid).is_ok()
    }

    fn pid_for_bus(&self, bus: &str) -> u32 {
        let Ok(connection) = self.bus() else {
            return 0;
        };
        block_on(async {
            let Ok(dbus) = zbus::fdo::DBusProxy::new(connection.connection()).await else {
                return 0u32;
            };
            let Ok(bus_name) = zbus::names::BusName::try_from(bus) else {
                return 0;
            };
            dbus.get_connection_unix_process_id(bus_name)
                .await
                .unwrap_or(0)
        })
    }

    /// Raise an app that accessibility does not list, by its X11 window. `why`
    /// says in the error what accessibility was missing.
    fn raise_unlisted_app(&self, app: &str, why: &str) -> Result<String> {
        let pid = apps::resolve_pid(app)?;
        let name = apps::list_apps()
            .ok()
            .and_then(|apps| apps.into_iter().find(|entry| entry.pid == pid).map(|entry| entry.name))
            .unwrap_or_else(|| app.to_string());
        match self.raise_x11_window(pid) {
            Ok(()) => Ok(format!("activated {name} (pid {pid})")),
            Err(error) => Err(DesktopError::new(format!(
                "{name} refused focus ({error}) — {why} and no X11 window could be raised"
            ))),
        }
    }

    /// The process a window says it belongs to (_NET_WM_PID).
    fn window_pid(&self, window: u32) -> Option<u32> {
        let (connection, _) = self.x11().ok()?;
        let atom = connection.intern_atom(true, b"_NET_WM_PID").ok()?.reply().ok()?.atom;
        if atom == 0 {
            return None;
        }
        let reply = connection.get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1).ok()?.reply().ok()?;
        reply.value32().and_then(|mut values| values.next()).filter(|pid| *pid != 0)
    }

    /// The process whose window is on top at a point, from the X server's own
    /// hit test, which passes over click-through windows. Goes down through the
    /// window manager's frames: the innermost window that names a process wins.
    fn pid_at(&self, x: i16, y: i16) -> Option<u32> {
        let (connection, screen) = self.x11().ok()?;
        let root = connection.setup().roots[*screen].root;
        let (mut window, mut found) = (root, None);
        for _ in 0..16 {
            let child = connection.translate_coordinates(root, window, x, y).ok()?.reply().ok()?.child;
            if child == 0 {
                break;
            }
            window = child;
            found = self.window_pid(window).or(found);
        }
        found.filter(|pid| *pid != std::process::id())
    }

    /// The process that has the X keyboard focus.
    fn focused_pid(&self) -> Option<u32> {
        let (connection, _) = self.x11().ok()?;
        let mut window = connection.get_input_focus().ok()?.reply().ok()?.focus;
        // 0 and 1 are None and PointerRoot, not windows.
        for _ in 0..16 {
            if window <= 1 {
                return None;
            }
            if let Some(pid) = self.window_pid(window) {
                return Some(pid);
            }
            window = connection.query_tree(window).ok()?.reply().ok()?.parent;
        }
        None
    }

    fn move_pointer(&self, x: f64, y: f64) -> Result<()> {
        // Every pointer action here moves the real pointer (#55).
        crate::policy::check_foreground("act there with the real pointer")?;
        // XTEST MotionNotify takes i16 screen coords — reject out-of-range or
        // non-finite values instead of silently clamping via `as i16`.
        let xi = to_xtest_coord(x, "x")?;
        let yi = to_xtest_coord(y, "y")?;
        let (connection, screen) = self.x11()?;
        let root = connection.setup().roots[*screen].root;
        connection
            .xtest_fake_input(6 /* MotionNotify */, 0, 0, root, xi, yi, 0)
            .map_err(|error| DesktopError::new(format!("could not move pointer: {error}")))?
            .check()
            .map_err(|error| DesktopError::new(format!("could not move pointer: {error}")))?;
        connection
            .flush()
            .map_err(|error| DesktopError::new(format!("X11 flush failed: {error}")))?;
        Ok(())
    }

    /// Move the pointer to where a press will land. GTK can drop a press that
    /// arrives before it has handled the pointer crossing into the widget
    /// (seen with plain buttons under bspwm), so give it a moment first.
    fn move_pointer_to_press(&self, x: f64, y: f64) -> Result<()> {
        self.move_pointer(x, y)?;
        std::thread::sleep(POINTER_SETTLE);
        Ok(())
    }

    fn button(&self, button: u8, press: bool) -> Result<()> {
        let (connection, screen) = self.x11()?;
        let root = connection.setup().roots[*screen].root;
        // 4 = ButtonPress, 5 = ButtonRelease
        connection
            .xtest_fake_input(if press { 4 } else { 5 }, button, 0, root, 0, 0, 0)
            .map_err(|error| DesktopError::new(format!("could not send button event: {error}")))?;
        connection
            .flush()
            .map_err(|error| DesktopError::new(format!("X11 flush failed: {error}")))?;
        Ok(())
    }

    fn tap_button(&self, button: u8) -> Result<()> {
        self.button(button, true)?;
        self.button(button, false)
    }

    fn keyboard_mapping(&self) -> Result<(GetKeyboardMappingReply, u8)> {
        let (connection, _) = self.x11()?;
        let setup = connection.setup();
        let first = setup.min_keycode;
        let count = setup.max_keycode - setup.min_keycode + 1;
        let mapping = connection
            .get_keyboard_mapping(first, count)
            .map_err(|error| DesktopError::new(format!("could not read keymap: {error}")))?
            .reply()
            .map_err(|error| DesktopError::new(format!("could not read keymap: {error}")))?;
        Ok((mapping, first))
    }

    /// Find a keycode (and whether shift is needed) producing `keysym`.
    fn keycode_for(&self, keysym: u32) -> Result<Option<(Keycode, bool)>> {
        let (mapping, first) = self.keyboard_mapping()?;
        let per = mapping.keysyms_per_keycode as usize;
        for (index, chunk) in mapping.keysyms.chunks(per).enumerate() {
            if chunk.first().copied() == Some(keysym) {
                return Ok(Some((first + index as u8, false)));
            }
            if per > 1 && chunk.get(1).copied() == Some(keysym) {
                return Ok(Some((first + index as u8, true)));
            }
        }
        Ok(None)
    }

    /// Prefer Shift_L, then Shift_R — never send an unshifted key when
    /// the caller asked for Shift (that types the wrong character).
    fn shift_keycode(&self, what: &str) -> Result<Keycode> {
        for keysym in [0xffe1 /* Shift_L */, 0xffe2 /* Shift_R */] {
            if let Some((code, _)) = self.keycode_for(keysym)? {
                return Ok(code);
            }
        }
        Err(DesktopError::new(format!(
            "Shift is required for this {what} but no Shift key is available \
             on the current keyboard layout"
        )))
    }

    fn tap_keycode(&self, keycode: Keycode, shift: bool) -> Result<()> {
        let shift_code = if shift { Some(self.shift_keycode("character")?) } else { None };
        if let Some(code) = shift_code {
            self.key(code, true)?;
        }
        let tapped = self.key(keycode, true).and_then(|()| self.key(keycode, false));
        // Always release Shift if we pressed it, even when the key tap fails.
        let released = shift_code.map(|code| self.key(code, false));
        match (tapped, released) {
            (Err(error), _) => Err(error),
            (Ok(()), Some(Err(error))) => Err(error),
            (Ok(()), _) => Ok(()),
        }
    }

    fn key(&self, keycode: Keycode, press: bool) -> Result<()> {
        let (connection, screen) = self.x11()?;
        let root = connection.setup().roots[*screen].root;
        // 2 = KeyPress, 3 = KeyRelease
        connection
            .xtest_fake_input(if press { 2 } else { 3 }, keycode, 0, root, 0, 0, 0)
            .map_err(|error| DesktopError::new(format!("could not send key event: {error}")))?;
        connection
            .flush()
            .map_err(|error| DesktopError::new(format!("X11 flush failed: {error}")))?;
        Ok(())
    }

    /// Type one character, remapping a scratch keycode when the current layout
    /// cannot produce it. This is how xdotool handles accented and non-Latin
    /// text, and without it typing would silently drop characters.
    fn type_char(&self, character: char) -> Result<()> {
        let keysym = char_to_keysym(character);
        if let Some((keycode, shift)) = self.keycode_for(keysym)? {
            return self.tap_keycode(keycode, shift);
        }

        let (connection, _) = self.x11()?;
        let (mapping, first) = self.keyboard_mapping()?;
        let per = mapping.keysyms_per_keycode as usize;
        // A keycode whose every slot is NoSymbol is free to borrow.
        let scratch = mapping
            .keysyms
            .chunks(per)
            .position(|chunk| chunk.iter().all(|symbol| *symbol == 0))
            .map(|index| first + index as u8)
            .ok_or_else(|| {
                DesktopError::new(format!(
                    "'{character}' is not on the current keyboard layout and no spare keycode is free"
                ))
            })?;

        let set_mapping = |symbol: u32, verb: &str| -> Result<()> {
            connection
                .change_keyboard_mapping(1, scratch, per as u8, &vec![symbol; per])
                .map_err(|error| DesktopError::new(format!("could not {verb} keycode: {error}")))
                .and_then(|cookie| {
                    cookie
                        .check()
                        .map_err(|error| DesktopError::new(format!("could not {verb} keycode: {error}")))
                })
                .and_then(|()| {
                    connection
                        .flush()
                        .map_err(|error| DesktopError::new(format!("X11 flush failed: {error}")))
                })
        };
        let result = set_mapping(keysym, "remap").and_then(|()| self.tap_keycode(scratch, false));

        // Always hand the keycode back, even if the tap failed, or the user's
        // keyboard keeps our borrowed mapping. Surface cleanup failures after
        // the tap result so a successful type never leaves a remapped key.
        let restore = set_mapping(0, "restore");
        match (result, restore) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(tap), _) => Err(tap),
            (Ok(()), Err(cleanup)) => Err(cleanup),
        }
    }

    /// `clip` is the visible part of the window and the scroll containers
    /// around `element`, in window coordinates (which native Wayland clients
    /// report too). Off-screen nodes are skipped with their subtrees unless
    /// `offscreen` asked for everything; nothing in a minimized window is.
    /// `node` is what `element` read as, when a search has read it already.
    fn walk(
        &mut self, walk: &mut Walk, element: &ElementRef, node: Option<Node>, depth: usize, clip: Option<Bounds>, iconified: bool,
    ) -> Visit {
        let limits = walk.options;
        // Count every node we inspect — unnamed non-interactive parents still
        // cost D-Bus round-trips and must not bypass `max_elements`.
        if depth > limits.max_depth || walk.visited >= limits.max_elements {
            return Visit::Nothing;
        }
        let Some(node) = node.or_else(|| block_on(self.read(element, depth > 0, limits.offscreen || iconified))) else {
            return Visit::Nothing;
        };
        let Node { name, role, count, children, state, window: extents, screen } = if walk.wraps { node.unwrap() } else { node };
        walk.visited += 1;
        // Nothing answered: the element is gone, and says nothing of the
        // others.
        if role == Role::Invalid && state.is_none() && children.is_none() {
            return Visit::Nothing;
        }

        let has = |flag: State| state.is_some_and(|state| state.contains(flag));
        let iconified = iconified || has(State::Iconified);
        let floats = floats(role);
        // SHOWING is VISIBLE with every ancestor visible too, which toolkits
        // clear for content scrolled out of view. An unreadable state says
        // nothing either way.
        let not_showing = state.is_some() && !has(State::Showing);
        let row = is_row(role);
        // A showing leaf that is not a row is not checked against the view:
        // its container already was, and leaves are most of a tree.
        let bounds = if depth > 0 && (children.as_ref().is_none_or(|children| !children.is_empty()) || row || floats || not_showing) {
            // GTK3 says a viewport scrolled far enough is not showing, and has
            // no place, while its content shows: look inside.
            extents
                .filter(|rect| !(role == Role::Viewport && rect.0 == i32::MIN || walk.wraps && linux_rows::is_too_tall(*rect)))
                .map(to_bounds)
        } else {
            None
        };
        if depth > 0 && !limits.offscreen && !iconified && outline::is_off_screen(bounds, clip, not_showing, floats, row) {
            walk.skipped += 1;
            return Visit::Skipped { header: is_header(role), window: extents, screen };
        }
        // Only windows on screen (or minimized) count as something a dialog
        // could block.
        if depth == 1 {
            walk.frames += 1;
        }
        if depth > 0
            && walk.find_dialogs
            && matches!(role, Role::Dialog | Role::Alert | Role::FileChooser)
            && has(State::Modal)
        {
            walk.dialogs.push((element.clone(), depth));
        }

        let interactive = matches!(
            role,
            Role::Button
                | Role::CheckBox
                | Role::ComboBox
                | Role::Entry
                | Role::Link
                | Role::ListItem
                | Role::MenuItem
                | Role::PasswordText
                | Role::RadioButton
                | Role::Slider
                | Role::SpinButton
                | Role::Text
                | Role::ToggleButton
                | Role::TreeItem
        ) || (role == Role::TableCell && !name.is_empty());
        // GTK tree views (file managers, settings lists) expose each row as
        // table cells with no row object, so a named cell is how a model
        // picks a row; see `click`, which selects it rather than activating.

        if !name.is_empty() || interactive {
            let mut row = "  ".repeat(depth);
            if interactive {
                walk.next_id += 1;
                row.push_str(&format!("[e{}] ", walk.next_id));
                let fingerprint = Fingerprint { role: format!("{role:?}"), name: name.clone() };
                self.registry.insert(walk.next_id, (element.clone(), fingerprint));
            }
            row.push_str(&format!("{role:?}"));
            if !name.is_empty() {
                row.push_str(&format!(" \"{}\"", truncate(&name, 120)));
            }
            // Screen bounds let a model fall back to coordinates when an element
            // has no usable action, and make a wrong-looking click diagnosable.
            if interactive && let Some((x, y, width, height)) = screen.filter(|(_, _, w, h)| *w > 0 && *h > 0) {
                let (x, y) = (f64::from(x) + f64::from(width) / 2.0, f64::from(y) + f64::from(height) / 2.0);
                row.push_str(&format!(" @({x:.0},{y:.0})"));
            }
            // GTK tree views have no row objects: a row is a run of cells at
            // the same height. Its cells print on the first one's line, the
            // way a person reads the row; their ids stay valid.
            let cell_rect = (role == Role::TableCell && !name.is_empty())
                .then_some(extents)
                .flatten()
                .filter(|(_, _, _, height)| *height > 0);
            let same_row = match (&walk.cell_row, cell_rect) {
                (Some((line, top, height, _)), Some((_, y, _, h))) => *line + 1 == walk.rows.len() && *top == y && *height == h,
                _ => false,
            };
            if same_row {
                let (line, _, _, names) = walk.cell_row.as_mut().expect("checked above");
                if names.contains(&name) {
                    // The same text again (a sidebar's icon and label cells): keep the
                    // line that says where to click.
                    if !walk.rows[*line].contains(" @(") && row.contains(" @(") {
                        walk.rows[*line] = row;
                    }
                } else {
                    walk.rows[*line].push_str(&format!(", \"{}\"", truncate(&name, 120)));
                    names.push(name.clone());
                }
            } else {
                walk.rows.push(row);
                walk.cell_row = cell_rect.map(|(_, y, _, h)| (walk.rows.len() - 1, y, h, vec![name.clone()]));
            }
        }

        // The window itself is the first clip; floating popups start their own.
        let clip = if floats {
            bounds.filter(Bounds::has_area)
        } else if clip.is_none() || matches!(role, Role::ScrollPane | Role::Viewport) {
            outline::narrow_clip(clip, bounds)
        } else {
            clip
        };
        // Rows of a list come in order, so once they run past the bottom of
        // the view the rest are off screen too: count them without a D-Bus
        // round trip per row. The rows above the view are found by asking for
        // the visible ones instead (`rows_in_view`).
        let ordered = is_ordered(role);
        let view = View::of(extents, screen, clip, walk.wraps);
        let listed = Visit::Listed { header: is_header(role), blank: role == Role::Panel && name.is_empty() && count == Some(0) };
        let mut seen_visible = false;
        // Headers and the like included.
        let mut seen_any = false;
        let mut searched = false;
        // The children still to list, once a search has found them.
        let mut found: Option<std::vec::IntoIter<usize>> = None;
        // AT-SPI refuses GetChildren past 65,536 children (a 20,000-file
        // folder in a four-column tree view). Those are walked one index at a
        // time instead, which stops at the bottom of the view like the rest.
        let total = children.as_ref().map_or(count.unwrap_or(0), Vec::len);
        let mut children = Children { list: children, total, fetched: HashMap::new(), nodes: HashMap::new() };
        let mut next = 0;
        let wrapped = walk.wraps;
        walk.wraps |= role == Role::Viewport && extents.is_some_and(|(x, ..)| x == i32::MIN);
        loop {
            let index = match &mut found {
                Some(found) => match found.next() {
                    Some(index) => index,
                    None => break,
                },
                None if next < total => next,
                None => break,
            };
            next = index + 1;
            if walk.visited >= limits.max_elements {
                walk.rows.push(format!(
                    "{}… truncated at {} elements — raise max_elements or target a child",
                    "  ".repeat(depth + 1),
                    limits.max_elements
                ));
                break;
            }
            if depth >= limits.max_depth {
                break;
            }
            if children.list.is_none() && !children.fetched.contains_key(&index) {
                self.fetch(element, &mut children, &(index..total.min(index + CHILD_BATCH)).collect::<Vec<_>>());
                // An app that counts children but does not give them by index.
                if children.fetched.is_empty() {
                    children.list = self.proxy(element).ok().and_then(|proxy| {
                        Some(block_on(proxy.get_children()).ok()?.iter().map(to_ref).collect())
                    });
                }
            }
            // A child that went away meanwhile, or that the app will not give.
            let Some(reference) = children.get(index) else {
                walk.visited += 1;
                continue;
            };
            let node = children.nodes.remove(&index);
            match self.walk(walk, &reference, node, depth + 1, clip, iconified) {
                // Hidden headers say nothing about where the rows are.
                Visit::Skipped { header: false, window, screen } if ordered && found.is_none() => {
                    let place = view.place(window, screen);
                    // A table's row can go on past its right edge.
                    let beside = seen_visible
                        && !searched
                        && matches!(place, Place::Beside | Place::Unknown)
                        && (2..=WIDE_TABLE).contains(&self.columns(element));
                    // A header row that stays put is followed by rows above
                    // the view.
                    let above = !searched && total - next > SEARCH_FROM && (!seen_visible || place == Place::Above);
                    if beside || above {
                        searched = true;
                        if let Some(rows) = self.rows_in_view(element, &mut children, next, beside, place == Place::Unknown, walk.wraps, &view, clip, &mut walk.looks) {
                            // Every other row is off screen; those found are
                            // counted as they are walked.
                            walk.skipped += total - next - rows.len();
                            found = Some(rows.into_iter());
                            continue;
                        }
                        // No answer to trust: read the rows in order after
                        // all. Under a visible header, take them all as off
                        // screen, or they leave no room for what follows.
                    }
                    if seen_visible || searched && seen_any {
                        walk.skipped += total - next;
                        break;
                    }
                }
                Visit::Listed { header, blank } => {
                    seen_any = true;
                    seen_visible |= !header && !(blank && index == 0);
                }
                _ => {}
            }
        }
        walk.wraps = wrapped;
        listed
    }

    /// Read everything the walk needs of one element. The requests go out
    /// together and their answers are awaited together: one round trip per
    /// element instead of five. The rectangle is asked for whether or not it
    /// is used; asking costs the app little, waiting for it separately cost a
    /// round trip. Only the children wait for the role and count, which are
    /// answered first: a leaf has none to ask for, and a long list is read as
    /// far as needed, unless `everything` is to be listed.
    async fn read(&self, element: &ElementRef, component: bool, everything: bool) -> Option<Node> {
        let component = component.then(|| self.component(element)).flatten();
        let component = component.as_ref();
        let proxy = self.proxy(element).ok()?;
        let rect = |coords| async move {
            match component {
                Some(component) => component.get_extents(coords).await.ok(),
                None => None,
            }
        };
        let family = async {
            let (role, count) = zip(proxy.get_role(), proxy.child_count()).await;
            let role = role.unwrap_or(Role::Invalid);
            let count = count.ok().map(|count| count.max(0) as usize);
            let children = match count {
                Some(0) => Some(Vec::new()),
                Some(count) if count > MOST_CHILDREN || count > WHOLE_LIST && is_ordered(role) && !everything => None,
                _ => proxy.get_children().await.ok().map(|list| list.iter().map(to_ref).collect()),
            };
            (role, count, children)
        };
        let ((role, count, children), ((name, state), (window, screen))) = zip(
            family,
            zip(zip(proxy.name(), proxy.get_state()), zip(rect(CoordType::Window), rect(CoordType::Screen))),
        )
        .await;
        Some(Node { name: name.unwrap_or_default(), role, count, children, state: state.ok(), window, screen })
    }

    /// Fetch children of a long list by index, in one round trip.
    fn fetch(&self, element: &ElementRef, children: &mut Children, indexes: &[usize]) {
        let Ok(proxy) = self.proxy(element) else { return };
        let wanted: Vec<usize> = indexes.iter().copied().filter(|index| !children.fetched.contains_key(index)).collect();
        let objects = block_on(join_all(wanted.iter().map(|index| proxy.get_child_at_index(*index as i32))));
        for (index, object) in wanted.into_iter().zip(objects) {
            if let Some(child) = object.ok().map(|object| to_ref(&object)).filter(|child| !child.path.ends_with("/null")) {
                children.fetched.insert(index, child);
            }
        }
    }

    /// How many columns a table says it has; 1 for a plain list.
    fn columns(&self, element: &ElementRef) -> usize {
        let Ok(connection) = self.bus() else { return 1 };
        block_on(async {
            let proxy = atspi::proxy::table::TableProxy::builder(connection.connection())
                .destination(element.bus.clone())
                .ok()?
                .path(element.path.clone())
                .ok()?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .ok()?;
            proxy.n_columns().await.ok()
        })
        .map_or(1, |columns| columns.max(1) as usize)
    }

    /// The children of an ordered container that are on screen, from index
    /// `from` on: `onward` from there, or wherever the list is scrolled to.
    /// `blind` when hidden rows have no place (GTK3), so that their rectangle
    /// alone tells them apart. `None` when the app's answers do not add up to
    /// a visible row.
    #[allow(clippy::too_many_arguments)]
    fn rows_in_view(
        &self, element: &ElementRef, children: &mut Children, from: usize, onward: bool, blind: bool, wraps: bool, view: &View,
        clip: Option<Bounds>, looks: &mut usize,
    ) -> Option<Vec<usize>> {
        let columns = self.columns(element);
        let wide = columns > WIDE_TABLE;
        // Far enough to reach the next row's cells, but not in a wide table.
        let gap = if wide { 1 } else { columns };
        let total = children.total;
        // A widget taller than its view holds a widget per row, and GTK3 then
        // hit-tests them one by one, in quadratic time.
        let hits = if onward || view.share.is_some() { Vec::new() } else { self.hits(element, view, wide) };
        let look = |indexes: &[usize]| {
            if children.list.is_none() {
                self.fetch(element, children, indexes);
            }
            let mut some: Vec<_> = indexes.iter().map(|index| children.get(*index)).collect();
            if blind {
                let rects = block_on(join_all(some.iter().map(|child| async move {
                    self.component(child.as_ref()?)?.get_extents(CoordType::Window).await.ok()
                })));
                for (child, rect) in some.iter_mut().zip(rects) {
                    child.take_if(|_| rect.is_some_and(|(x, ..)| x == i32::MIN));
                }
            }
            let reads = some.into_iter().map(|child| async move {
                let node = self.read(&child?, true, false).await?;
                Some(if wraps { node.unwrap() } else { node })
            });
            let nodes = block_on(join_all(reads));
            let looks = nodes.iter().map(|node| node.as_ref().map_or(Look::Hidden(Place::Unknown), |node| node.look(view, clip))).collect();
            children.nodes.extend(indexes.iter().copied().zip(nodes).filter_map(|(index, node)| Some((index, node?))));
            looks
        };
        let mut looker = Looker { look, left: looks };
        if onward {
            return linux_rows::onward(&mut looker, from, total, gap);
        }
        for (index, hit) in hits {
            // Read back: the child at that index is what was hit, and shows.
            let there = index >= from
                && index < total
                && self
                    .proxy(element)
                    .ok()
                    .and_then(|proxy| block_on(proxy.get_child_at_index(index as i32)).ok())
                    .is_some_and(|child| to_ref(&child) == hit);
            if there && (looker.look)(&[index]) == [Look::Visible] {
                return linux_rows::around(&mut looker, index, from, total, gap);
            }
        }
        let first = linux_rows::guess(&mut looker, view.share.as_ref(), from, total).or_else(|| linux_rows::seek(&mut looker, from, total))?;
        linux_rows::around(&mut looker, first, from, total, gap)
    }

    /// Children of `element` the app's own hit test finds in the view, each
    /// with the index it gives. Not every toolkit answers, and a covered
    /// window can answer for something else. `top` asks for the first row in
    /// view before any other.
    fn hits(&self, element: &ElementRef, view: &View, top: bool) -> Vec<(usize, ElementRef)> {
        let Some(component) = self.component(element) else { return Vec::new() };
        let points = view.points(top).into_iter().map(|(x, y)| component.get_accessible_at_point(x, y, CoordType::Screen));
        let mut under: Vec<ElementRef> = Vec::new();
        for object in block_on(join_all(points)).into_iter().flatten() {
            let hit = to_ref(&object);
            if !hit.path.ends_with("/null") && hit != *element && !under.contains(&hit) {
                under.push(hit);
            }
        }
        // The hit is often inside a row: climb to the child of `element`.
        let climbs = under.into_iter().map(|mut hit| async move {
            for _ in 0..4 {
                let proxy = self.proxy(&hit).ok()?;
                let (parent, index) = zip(proxy.parent(), proxy.get_index_in_parent()).await;
                let parent = to_ref(&parent.ok()?);
                if parent == *element {
                    return Some((usize::try_from(index.ok()?).ok()?, hit));
                }
                hit = parent;
            }
            None
        });
        block_on(join_all(climbs)).into_iter().flatten().collect()
    }

    /// Top-level application objects on the a11y bus, with their pids.
    fn applications(&mut self) -> Result<Vec<(ElementRef, String, u32)>> {
        self.ensure_accessibility();
        let connection = self.bus()?.connection().clone();
        let root = AccessibleProxy::builder(&connection)
            .destination("org.a11y.atspi.Registry")
            .and_then(|builder| builder.path("/org/a11y/atspi/accessible/root"))
            .map_err(|error| DesktopError::new(format!("bad registry address: {error}")))?;
        let root = block_on(root.cache_properties(zbus::proxy::CacheProperties::No).build())
            .map_err(|error| DesktopError::new(format!("no a11y registry: {error}")))?;

        let children = block_on(root.get_children())
            .map_err(|error| DesktopError::new(format!("could not list applications: {error}")))?;

        // Everyone is asked at once, so that one app that does not answer
        // costs the bound once, and nothing while its request stays open.
        let mut silent = std::mem::take(&mut self.silent);
        let mut asked = Vec::new();
        for child in children {
            let bus = child.name().map(|name| name.to_string()).unwrap_or_default();
            let path = child.path().to_string();
            // Resolve the a11y bus name to a Unix PID via D-Bus. Application.id
            // is a registry-assigned token, not a process id. The bus itself
            // answers, also for a frozen app.
            let pid = self.pid_for_bus(&bus);
            let greeting = silent
                .remove(&bus)
                .unwrap_or_else(|| Greeting::new(&connection, bus.clone(), path.clone()));
            asked.push((ElementRef { bus, path }, pid, greeting));
        }
        linux_bus::listen(asked.iter_mut().map(|(_, _, greeting)| greeting), linux_bus::GREETING);

        let mut applications = Vec::new();
        let mut names = Vec::new();
        for (reference, pid, mut greeting) in asked {
            let name = match greeting.answer().cloned().or_else(|| apps::accessible_name(pid).filter(|_| pid != 0)) {
                Some(name) => {
                    names.push((pid, name.clone()));
                    name
                }
                // Not remembered: the app rules must not take a guess for its name.
                None => greeting.guess.get_or_insert_with(|| guess_name(pid)).clone(),
            };
            if greeting.answer().is_none() {
                self.silent.insert(reference.bus.clone(), greeting);
            }
            applications.push((reference, name, pid));
        }
        apps::remember_accessible_names(names);
        Ok(applications)
    }

    /// Give apps that never told their name the time a slow one needs to, once
    /// for each. True when one did.
    fn hear_unnamed(&mut self) -> bool {
        let mut unnamed: Vec<_> = self.silent.values_mut().filter(|greeting| greeting.guess.is_some()).collect();
        linux_bus::listen(unnamed.iter_mut().map(|greeting| &mut **greeting), self.patience);
        unnamed.iter().any(|greeting| greeting.answer().is_some())
    }

    /// The app a query means.
    fn find(&mut self, app: &str) -> Result<(ElementRef, String, u32)> {
        let hit = match_application(&self.applications()?, app);
        // Only a pid or an exact name rules out an app whose name is a guess.
        let certain = hit.as_ref().is_ok_and(|(reference, name, pid)| {
            app.trim() == pid.to_string()
                || name.eq_ignore_ascii_case(app.trim())
                    && self.silent.get(&reference.bus).is_none_or(|greeting| greeting.guess.is_none())
        });
        let hit = if certain || !self.hear_unnamed() { hit } else { match_application(&self.applications()?, app) };
        let unnamed: Vec<_> = self.silent.values().filter_map(|greeting| greeting.guess.as_deref()).collect();
        match hit {
            Err(error) if !unnamed.is_empty() && !error.0.contains("matches several") => Err(DesktopError::new(format!(
                "{} — or it is one that {NOT_RESPONDING} and has not told its name: {}",
                error.0,
                unnamed.join(", ")
            ))),
            hit => hit,
        }
    }

    /// Whether an app answers, waiting for one that has not yet. One that was
    /// silent for longer gets a moment to have recovered.
    fn responds(&mut self, app: &ElementRef) -> bool {
        self.silent.get_mut(&app.bus).is_none_or(|greeting| {
            linux_bus::within(greeting.left(self.patience).max(linux_bus::GREETING), greeting).is_some()
        })
    }

    /// `find`, for reading or driving the app: an error when it is frozen.
    fn find_responding(&mut self, app: &str) -> Result<(ElementRef, String, u32)> {
        let (reference, mut name, pid) = self.find(app)?;
        if !self.responds(&reference) {
            return Err(self.not_responding(&format!("{name} (pid {pid})")));
        }
        if let Some(answer) = self.silent.get(&reference.bus).and_then(Greeting::answer).filter(|answer| !answer.is_empty()) {
            name = answer.clone();
        }
        Ok((reference, name, pid))
    }

    fn not_responding(&self, who: &str) -> DesktopError {
        DesktopError::new(format!(
            "{who} {NOT_RESPONDING} — it is frozen, or too busy to answer. Wait and try again, or take \
             a screenshot to see its window"
        ))
    }
}

/// What to call an app that has not told its name: what its window or its
/// process is called.
fn guess_name(pid: u32) -> String {
    apps::list_apps()
        .ok()
        .and_then(|apps| apps.into_iter().find(|app| app.pid == pid))
        .map(|app| app.name)
        .or_else(|| Some(std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim().to_string()))
        .unwrap_or_default()
}

/// Whether an AT-SPI action name is the one a click stands for.
fn is_press(name: &str) -> bool {
    name == "activate" || name.contains("press") || name.contains("click")
}

/// Prefer PID when the query is numeric, then an exact AT-SPI name match;
/// otherwise require a unique substring hit so `Code` cannot silently activate
/// `Visual Studio Code`. Duplicate exact names must be selected by pid.
fn match_application(
    applications: &[(ElementRef, String, u32)],
    query: &str,
) -> Result<(ElementRef, String, u32)> {
    let trimmed = query.trim();
    if let Ok(pid) = trimmed.parse::<u32>() {
        if pid != 0 {
            if let Some(hit) = applications.iter().find(|(_, _, app_pid)| *app_pid == pid) {
                return Ok(hit.clone());
            }
            return Err(DesktopError::new(format!(
                "no app on the accessibility bus has pid {pid}"
            )));
        }
    }

    let lowered = trimmed.to_lowercase();
    let exact: Vec<_> = applications
        .iter()
        .filter(|(_, name, _)| name.eq_ignore_ascii_case(trimmed))
        .cloned()
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        let pids = exact
            .iter()
            .map(|(_, _, pid)| pid.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(DesktopError::new(format!(
            "'{trimmed}' matches several apps exactly (pids {pids}) — pass a pid from list_apps"
        )));
    }
    let partial: Vec<_> = applications
        .iter()
        .filter(|(_, name, _)| name.to_lowercase().contains(&lowered))
        .cloned()
        .collect();
    match partial.as_slice() {
        [single] => Ok(single.clone()),
        [] => Err(DesktopError::new(format!(
            "no app on the accessibility bus matches '{trimmed}'. Toolkits only publish a tree \
             when accessibility is enabled — try screenshot plus coordinate clicks instead"
        ))),
        many => {
            let detail = many
                .iter()
                .map(|(_, name, pid)| {
                    if *pid == 0 {
                        name.clone()
                    } else {
                        format!("{name} (pid {pid})")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(DesktopError::new(format!(
                "'{trimmed}' matches several apps: {detail} — pass an exact name or pid from list_apps"
            )))
        }
    }
}

/// True when `(x, y)` lies inside an X11/XWayland window owned by `pid`.
fn point_in_x11_window_for_pid(pid: u32, x: f64, y: f64) -> bool {
    let Ok(windows) = std::panic::catch_unwind(Window::all) else {
        return false;
    };
    let Ok(windows) = windows else {
        return false;
    };
    let xi = x.round() as i32;
    let yi = y.round() as i32;
    for window in windows {
        if window.pid().unwrap_or(0) != pid {
            continue;
        }
        let Ok(wx) = window.x() else {
            continue;
        };
        let Ok(wy) = window.y() else {
            continue;
        };
        let width = window.width().unwrap_or(0);
        let height = window.height().unwrap_or(0);
        if xi >= wx && xi < wx + width as i32 && yi >= wy && yi < wy + height as i32 {
            return true;
        }
    }
    false
}

/// Largest window owned by `pid` (including minimized), for EWMH activation.
fn largest_window_id_for_pid(pid: u32) -> Result<u32> {
    // `Window::all` uses X11/`xcb` when `DISPLAY` is set — do not mutate
    // `WAYLAND_DISPLAY` (UB with concurrent threads).
    let windows = std::panic::catch_unwind(Window::all)
        .map_err(|_| DesktopError::new("window enumeration is not supported by this display server"))?
        .map_err(|error| DesktopError::new(format!("failed to enumerate windows: {error}")))?;

    let mut best: Option<(u32, u32, bool)> = None; // (area, id, minimized)
    for window in windows {
        if window.pid().unwrap_or(0) != pid {
            continue;
        }
        let width = window.width().unwrap_or(0);
        let height = window.height().unwrap_or(0);
        // Prefer real geometry; minimized windows may report 0×0 — still keep as fallback.
        let minimized = window.is_minimized().unwrap_or(false);
        let area = width.saturating_mul(height);
        let Ok(id) = window.id() else {
            continue;
        };
        let better = match best {
            None => true,
            Some((best_area, _, best_min)) => {
                (!minimized && best_min) || (minimized == best_min && area > best_area)
            }
        };
        if better {
            best = Some((area, id, minimized));
        }
    }
    best.map(|(_, id, _)| id).ok_or_else(|| {
        DesktopError::new(format!("pid {pid} has no raisable window — it may have no UI"))
    })
}

/// Map a character to an X11 keysym.
///
/// Latin-1 is its own keysym range; everything else uses the Unicode range
/// X11 reserves for exactly this purpose.
fn char_to_keysym(character: char) -> u32 {
    match character {
        '\n' => 0xff0a,
        '\t' => 0xff09,
        '\r' => 0xff0d,
        other => {
            let code = other as u32;
            if (0x20..=0xff).contains(&code) {
                code
            } else {
                0x0100_0000 + code
            }
        }
    }
}

/// Named keys the model can send, in X11 keysym terms.
fn named_keysym(key: &str) -> Option<u32> {
    match crate::keys::parse(key)? {
        Key::Char(character) => Some(char_to_keysym(character)),
        Key::Named(named) => Some(match named {
            Named::Return => 0xff0d,
            Named::Tab => 0xff09,
            Named::Escape => 0xff1b,
            Named::Space => 0x0020,
            Named::Backspace => 0xff08,
            Named::Delete | Named::ForwardDelete => 0xffff,
            Named::Up => 0xff52,
            Named::Down => 0xff54,
            Named::Left => 0xff51,
            Named::Right => 0xff53,
            Named::Home => 0xff50,
            Named::End => 0xff57,
            Named::PageUp => 0xff55,
            Named::PageDown => 0xff56,
            Named::Insert => 0xff63,
            // XK_F1 is 0xffbe and the function keys run contiguously to F35.
            Named::F(n) => 0xffbe + u32::from(n) - 1,
            Named::Numpad(digit) => 0xffb0 + u32::from(digit),
            Named::NumpadAdd => 0xffab,
            Named::NumpadSubtract => 0xffad,
            Named::NumpadMultiply => 0xffaa,
            Named::NumpadDivide => 0xffaf,
            Named::NumpadDecimal => 0xffae,
            Named::NumpadEnter => 0xff8d,
            Named::NumpadEquals => 0xffbd,
        }),
    }
}

/// Modifier names to keysyms. `cmd` becomes Super, matching the Windows path.
fn modifier_keysym(modifier: &str) -> Option<u32> {
    Some(match modifier.to_lowercase().as_str() {
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" | "option" => 0xffe9,
        "cmd" | "command" | "super" | "meta" | "win" => 0xffeb,
        _ => return None,
    })
}

fn to_xtest_coord(value: f64, axis: &str) -> Result<i16> {
    if !value.is_finite() {
        return Err(DesktopError::new(format!(
            "pointer {axis} coordinate must be finite (got {value})"
        )));
    }
    if value < f64::from(i16::MIN) || value > f64::from(i16::MAX) {
        return Err(DesktopError::new(format!(
            "pointer {axis} coordinate {value} is outside the XTEST i16 range \
             ({min}..={max})",
            min = i16::MIN,
            max = i16::MAX,
        )));
    }
    Ok(value as i16)
}

// AT-SPI can contain only some running apps. Keep X11-only windows available
// for screenshots and coordinate input, even while the accessibility bus works.
fn format_linux_app_list(accessible: Vec<(String, u32)>, windows: Vec<super::AppInfo>) -> String {
    let accessible: Vec<(String, u32)> =
        accessible.into_iter().filter(|(name, _)| !name.is_empty()).collect();
    // A window whose pid the bus also reports is listed once, as the bus entry.
    let (merged, remaining): (Vec<_>, Vec<_>) = windows
        .into_iter()
        .partition(|app| app.pid != 0 && accessible.iter().any(|(_, pid)| *pid == app.pid));
    // The marker follows the focused window: onto its bus entry when the pids
    // match, otherwise it stays on the window's own line, so it appears once.
    let focused_pid = merged.iter().find(|app| app.frontmost).map(|app| app.pid);

    let mut entries: Vec<(bool, String)> = accessible
        .iter()
        .map(|(name, pid)| {
            let frontmost = focused_pid == Some(*pid);
            let marker = if frontmost { "  FRONTMOST" } else { "" };
            let class = merged.iter().find(|app| *pid != 0 && app.pid == *pid);
            let (class, id) = class.map_or(("", ""), |app| (&app.name, &app.id));
            let note = crate::policy::listing_note(*pid, name, id)
                .or_else(|| crate::policy::listing_note(*pid, class, id))
                .or_else(|| crate::policy::read_only_note(*pid, &[name, class, id]))
                .map(|note| format!("  ({note})"))
                .unwrap_or_default();
            let name = super::escape_app_field(name);
            let line = if *pid == 0 {
                format!("{name}  [a11y]{note}{marker}")
            } else {
                format!("{name}  [a11y]  pid={pid}{note}{marker}")
            };
            (frontmost, line)
        })
        .collect();
    let mut notes = Vec::new();
    if !remaining.is_empty() {
        // Window lines end in `windows=N` or a quoted title unless marked.
        for line in format_app_list(remaining).lines() {
            if line.starts_with("note: ") {
                notes.push(line.to_owned());
            } else {
                entries.push((line.ends_with("  FRONTMOST"), line.to_owned()));
            }
        }
    }
    entries.sort_by_key(|(frontmost, line)| (!frontmost, line.to_lowercase()));
    entries.into_iter().map(|(_, line)| line).chain(notes).collect::<Vec<_>>().join("\n")
}

impl Desktop for LinuxDesktop {
    fn list_apps(&mut self) -> Result<String> {
        let windows = apps::list_apps();
        let accessible: Vec<(String, u32)> = self
            .applications()
            .unwrap_or_default()
            .into_iter()
            .map(|(_, name, pid)| (name, pid))
            .collect();
        // Minimal WMs may not publish the EWMH properties xcap needs.
        if accessible.iter().all(|(name, _)| name.is_empty()) {
            return Ok(format_app_list(windows?));
        }
        Ok(format_linux_app_list(accessible, windows.unwrap_or_default()))
    }

    fn learn_names(&mut self) {
        let _ = self.applications();
        if self.hear_unnamed() {
            let _ = self.applications();
        }
    }

    fn limit_patience(&mut self, limit: Option<Duration>) {
        self.patience = limit.unwrap_or(linux_bus::PATIENCE).clamp(linux_bus::GREETING, linux_bus::PATIENCE);
    }

    fn snapshot_app(&self) -> Option<(u32, String)> {
        self.snapshot_app.clone()
    }

    fn receiver(&mut self, at: InputAt) -> Option<u32> {
        match at {
            InputAt::Keyboard => self
                .focused_pid()
                .or_else(|| apps::list_apps().ok()?.into_iter().find(|app| app.frontmost).map(|app| app.pid)),
            InputAt::Pointer => {
                let (connection, screen) = self.x11().ok()?;
                let root = connection.setup().roots[*screen].root;
                let pointer = connection.query_pointer(root).ok()?.reply().ok()?;
                self.pid_at(pointer.root_x, pointer.root_y)
            }
            InputAt::Screen(x, y) => self.pid_at(to_xtest_coord(x, "x").ok()?, to_xtest_coord(y, "y").ok()?),
        }
    }

    fn resolve_pid(&mut self, app: &str) -> Result<u32> {
        // Prefer AT-SPI's application list (same names `list_apps` shows when
        // a11y is up). Ambiguous exact matches must stay errors — falling through
        // to xcap can pick the wrong process. Only fall back when a11y is down
        // or the name is simply absent from the bus.
        match self.find(app) {
            Ok((_, _, 0)) => apps::resolve_pid(app),
            Ok((_, _, pid)) => Ok(pid),
            Err(error) if error.0.contains("matches several apps") => Err(error),
            Err(_) => apps::resolve_pid(app),
        }
    }

    fn get_app_state(&mut self, app: &str, options: &StateOptions) -> Result<String> {
        // Invalidate prior snapshot IDs even if this refresh fails to find `app`.
        self.registry.clear();
        self.snapshot_app = None;
        let (reference, name, pid) = self.find_responding(app)?;
        self.snapshot_app = Some((pid, app.to_string()));

        let mut walk = Walk::new(*options, true);
        self.walk(&mut walk, &reference, None, 0, None, false);
        // A modal dialog blocks the window behind it: list only the dialog,
        // since nothing else takes input until it is dismissed.
        let dialogs = walk.blocking_dialogs();
        let scoped = !dialogs.is_empty();
        // Which dialogs scoped the read, named in the note (#44).
        let mut blockers = Vec::new();
        if scoped {
            self.registry.clear();
            walk = Walk::new(*options, false);
            for dialog in dialogs {
                if let Ok(proxy) = self.proxy(&dialog) {
                    let title = block_on(proxy.name()).unwrap_or_default();
                    let role = block_on(proxy.get_role()).map(|role| format!("{role:?}")).unwrap_or_else(|_| "Dialog".into());
                    blockers.push(outline::dialog_label(&role, &title, None));
                }
                self.walk(&mut walk, &dialog, None, 0, None, false);
            }
        }
        // Part of a tree would read as all of it.
        if self.bus().is_err() {
            self.registry.clear();
            return Err(DesktopError::new(format!(
                "{name} (pid {pid}) {NOT_RESPONDING} — it stopped answering while it was read, for {} s. \
                 Wait and try again, or take a screenshot to see its window",
                linux_bus::SILENCE.as_secs()
            )));
        }

        let mut lines = vec![name];
        if scoped {
            lines.push(outline::dialog_note(&blockers));
        }
        if options.ocr == OcrMode::Always {
            lines.push("note: OCR is not available on Linux".to_string());
        }
        lines.push(String::new());
        lines.extend(walk.rows);
        if walk.skipped > 0 {
            lines.push(outline::offscreen_line(walk.skipped));
        }
        if walk.next_id == 0 {
            lines.push(
                "no interactive elements exposed — use screenshot and click with coordinates"
                    .to_string(),
            );
        }
        Ok(lines.join("\n"))
    }

    fn activate_app(&mut self, app: &str) -> Result<String> {
        crate::policy::check_foreground(&format!("bring {app} to the front"))?;
        // Prefer AT-SPI grab_focus (portable), then fall back to EWMH raise —
        // dialogs often refuse Component.grab_focus even when X11 can activate.
        if app.trim().is_empty() {
            return Err(DesktopError::new(
                "missing required argument 'app' — pass an app name from list_apps",
            ));
        }
        let applications = match self.applications() {
            Ok(apps) => apps,
            Err(_) => {
                // list_apps can still enumerate X11 windows when AT-SPI is down;
                // activate those via EWMH instead of failing on the missing bus.
                return self.raise_unlisted_app(app, "accessibility is unavailable");
            }
        };
        let (reference, name, a11y_pid) = match match_application(&applications, app) {
            Ok(hit) => hit,
            Err(error) => {
                // Ambiguous matches must stay fail-closed (ask for a pid). Only
                // fall back to X11 when AT-SPI has no match at all.
                if error.0.contains("matches several") {
                    return Err(error);
                }
                return self.raise_unlisted_app(app, "no AT-SPI match");
            }
        };

        // The application object itself cannot take focus; its first frame can.
        // A frozen app gives neither, but its window can still be raised.
        let frames = if self.responds(&reference) { self.children_of(&reference) } else { Vec::new() };
        for child in frames {
            if self.grab_focus(&child).unwrap_or(false) {
                return Ok(format!("activated {name}"));
            }
        }

        let pid = if a11y_pid != 0 {
            a11y_pid
        } else {
            // AT-SPI often omits a usable pid; xcap window grouping still can.
            apps::resolve_pid(&name)
                .or_else(|_| apps::resolve_pid(app))
                .map_err(|error| {
                    DesktopError::new(format!(
                        "{name} refused AT-SPI focus and no X11 window matched ({error})"
                    ))
                })?
        };

        match self.raise_x11_window(pid) {
            Ok(()) => Ok(format!("activated {name} (pid {pid})")),
            Err(error) => Err(DesktopError::new(format!(
                "{name} refused focus ({error}) — window managers vary here. The other tools do \
                 not need it focused, so carry on without activating it"
            ))),
        }
    }

    fn click(&mut self, target: Point, click_count: u32) -> Result<String> {
        self.ensure_accessibility();
        // Prefer the element's own action. Wayland clients cannot learn their
        // absolute screen position, so AT-SPI reports geometry relative to the
        // window and synthetic clicks would land in the wrong place. Invoking
        // the action sidesteps coordinates entirely, and matches what the
        // Windows backend does with the Invoke pattern.
        if let Point::Element(id) = target {
            let reference = self.element(id)?;
            // A table cell's action is "activate", which in a GTK tree view
            // is a double-click (Thunar opens the file). A single click
            // selects, so it goes through the pointer like a person's would.
            let cell = self.registry.get(&id).is_some_and(|(_, recorded)| recorded.role == "TableCell");
            // A text field's action does not move keyboard focus, which is what
            // a click on it is for: focus it, so typing that follows lands there.
            let field = self.registry.get(&id).is_some_and(|(_, recorded)| matches!(recorded.role.as_str(), "Text" | "Entry" | "PasswordText"));
            if click_count <= 1 && field && self.grab_focus(&reference).unwrap_or(false) {
                if let Ok((x, y)) = self.center(&reference) {
                    AgentCursor::shared().press(x, y);
                }
                return Ok(format!("focused e{id}"));
            }
            if click_count <= 1 && !cell {
                // Wait for the agent pointer to land before invoking, matching Win/Mac.
                // Skip native Wayland — AT-SPI bounds are window-relative and would mis-fly.
                if !crate::capture::on_wayland() || self.element_is_x11_backed(&reference) {
                    if let Ok((x, y)) = self.center(&reference) {
                        AgentCursor::shared().press(x, y);
                    }
                }
                if matches!(self.run_named_action(&reference, is_press), Some(Ok(()))) {
                    return Ok(format!("pressed e{id}"));
                }
                self.bus()?;
            }
            // Native Wayland clients report window-relative geometry; XTEST
            // clicks would land on the wrong place. XWayland/X11 apps are fine.
            if crate::capture::on_wayland() && !self.element_is_x11_backed(&reference) {
                return Err(DesktopError::new(format!(
                    "e{id} cannot be clicked via coordinates on Wayland — AT-SPI bounds are \
                     window-relative. Use screenshot + absolute screen coordinates, invoke a \
                     single-click action, or activate an X11/XWayland client"
                )));
            }
        }

        let (x, y) = self.point_coordinates(target)?;
        AgentCursor::shared().press(x, y);
        self.move_pointer_to_press(x, y)?;
        for _ in 0..click_count.max(1) {
            self.tap_button(BUTTON_LEFT)?;
        }
        Ok(format!("clicked at ({x:.0}, {y:.0}) via cursor{}", count_suffix(click_count)))
    }

    fn right_click(&mut self, target: Point) -> Result<String> {
        self.ensure_accessibility();
        let (x, y) = self.point_coordinates(target)?;
        AgentCursor::shared().press(x, y);
        self.move_pointer_to_press(x, y)?;
        self.button(BUTTON_RIGHT, true)?;
        if let Err(error) = self.button(BUTTON_RIGHT, false) {
            let _ = self.button(BUTTON_RIGHT, false);
            return Err(error);
        }
        Ok(format!("right-clicked at ({x:.0}, {y:.0}) via cursor"))
    }

    fn locate(&mut self, target: Point) -> Result<(f64, f64)> {
        self.ensure_accessibility();
        self.point_coordinates(target)
    }

    fn hover(&mut self, target: Point) -> Result<String> {
        self.ensure_accessibility();
        let (x, y) = self.point_coordinates(target)?;
        AgentCursor::shared().show(x, y);
        self.move_pointer(x, y)?;
        Ok(format!(
            "hovering at ({x:.0}, {y:.0}) via cursor — call get_app_state or screenshot to see what appeared"
        ))
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<String> {
        self.ensure_accessibility();
        let (from_x, from_y) = self.point_coordinates(from)?;
        let (to_x, to_y) = self.point_coordinates(to)?;
        AgentCursor::shared().show(from_x, from_y);
        self.move_pointer_to_press(from_x, from_y)?;
        // Fly the overlay to the destination *before* button-down so the
        // blocking wait cannot hold a stationary press (Bugbot: drag timing).
        AgentCursor::shared().press(to_x, to_y);
        self.button(BUTTON_LEFT, true)?;
        // A single jump can read as a click to apps that track motion, so step.
        // Release the button before propagating any motion error, or the
        // session is left mid-drag.
        let motion = (|| -> Result<()> {
            for step in 1..=10 {
                let progress = f64::from(step) / 10.0;
                let x = from_x + (to_x - from_x) * progress;
                let y = from_y + (to_y - from_y) * progress;
                if step % 3 == 0 {
                    AgentCursor::shared().glide(x, y);
                }
                self.move_pointer(x, y)?;
            }
            Ok(())
        })();
        let release = self.button(BUTTON_LEFT, false);
        motion?;
        release?;
        Ok(format!(
            "dragged ({from_x:.0}, {from_y:.0}) → ({to_x:.0}, {to_y:.0}) via cursor"
        ))
    }

    fn click_with(&mut self, target: Point, click_count: u32, button: Button, mods: Mods) -> Result<String> {
        self.ensure_accessibility();
        let (x, y) = self.point_coordinates(target)?;
        let what = match target {
            Point::Element(id) => format!("e{id}"),
            Point::Screen(..) => format!("at ({x:.0}, {y:.0})"),
        };
        let codes = self.mod_keycodes(mods)?;
        AgentCursor::shared().press(x, y);
        self.move_pointer_to_press(x, y)?;
        let number = match button {
            Button::Left => BUTTON_LEFT,
            Button::Middle => BUTTON_MIDDLE,
            Button::Right => BUTTON_RIGHT,
        };
        self.press_keycodes(&codes)?;
        let clicked = (|| -> Result<()> {
            for _ in 0..click_count.max(1) {
                self.button(number, true)?;
                self.button(number, false)?;
            }
            Ok(())
        })();
        if clicked.is_err() {
            let _ = self.button(number, false);
        }
        self.release_keycodes(&codes);
        clicked?;
        Ok(format!("clicked {what} via cursor{}{}", count_suffix(click_count), describe_extras(button, mods)))
    }

    fn drag_with(&mut self, from: Point, to: Point, mods: Mods) -> Result<String> {
        let codes = self.mod_keycodes(mods)?;
        self.press_keycodes(&codes)?;
        let dragged = self.drag(from, to);
        self.release_keycodes(&codes);
        Ok(format!("{}{}", dragged?, describe_extras(Button::Left, mods)))
    }

    fn scroll_with(&mut self, direction: ScrollDirection, amount: i32, element: Option<u32>, mods: Mods) -> Result<String> {
        let codes = self.mod_keycodes(mods)?;
        self.press_keycodes(&codes)?;
        let scrolled = self.scroll(direction, amount, element);
        self.release_keycodes(&codes);
        Ok(format!("{}{}", scrolled?, describe_extras(Button::Left, mods)))
    }

    fn perform_action(&mut self, id: u32, action: ElementAction) -> Result<String> {
        self.ensure_accessibility();
        let reference = self.element(id)?;
        let (role, name) = self.role_and_name(&reference);
        let role_name = format!("{role:?}");
        let names = self.action_names(&reference);
        let has = |test: &dyn Fn(&str) -> bool| names.iter().any(|name| test(name));
        let toggleable = matches!(role, Role::CheckBox | Role::ToggleButton | Role::RadioButton | Role::CheckMenuItem | Role::RadioMenuItem);
        let expander = |name: &str| name.contains("expand") || name == "open";
        let collapser = |name: &str| name.contains("collapse") || name.contains("contract") || name == "close";
        let menu = |name: &str| name.contains("menu") || name.contains("popup");
        let selector = |name: &str| name.contains("select");
        let value = self.value_proxy(&reference).filter(|proxy| block_on(proxy.current_value()).is_ok());
        let states = self.proxy(&reference).ok().and_then(|proxy| block_on(proxy.get_state()).ok());
        self.bus()?;
        // GTK 3 reports an expander as a toggle button with the expandable state,
        // and no expand action: its press opens or closes it.
        let expandable = states.as_ref().is_some_and(|state| state.contains(State::Expandable));
        let expanded = states.as_ref().is_some_and(|state| state.contains(State::Expanded));
        // A row picked through its table or list's Selection interface.
        let selectable_row = matches!(role, Role::TableCell | Role::ListItem | Role::TreeItem | Role::PageTab | Role::TableRow);
        let mut supported = Vec::new();
        if has(&is_press) {
            supported.push(ElementAction::Press);
        }
        if has(&|name| name.contains("toggle")) || (toggleable && has(&is_press)) {
            supported.push(ElementAction::Toggle);
        }
        if has(&expander) || (expandable && has(&is_press)) {
            supported.push(ElementAction::Expand);
        }
        if has(&collapser) || (expandable && has(&is_press)) {
            supported.push(ElementAction::Collapse);
        }
        if has(&menu) {
            supported.push(ElementAction::ShowMenu);
        }
        if has(&selector) || selectable_row {
            supported.push(ElementAction::Select);
        }
        if value.is_some() {
            supported.extend([ElementAction::Increment, ElementAction::Decrement]);
        }
        supported.extend([ElementAction::ScrollIntoView, ElementAction::Raise]);
        let unsupported = || unsupported_action(action, id, &role_name, &name, &supported);
        let run = |pick: &dyn Fn(&str) -> bool| -> Result<String> {
            match self.run_named_action(&reference, pick) {
                Some(result) => result.map(|()| format!("{} e{id}", action.past())),
                None => Err(unsupported()),
            }
        };
        match action {
            ElementAction::Press => run(&is_press),
            ElementAction::Toggle => {
                if has(&|name| name.contains("toggle")) {
                    run(&|name: &str| name.contains("toggle"))
                } else if toggleable {
                    run(&is_press)
                } else {
                    Err(unsupported())
                }
            }
            ElementAction::Expand | ElementAction::Collapse
                if expandable && !(if action == ElementAction::Expand { has(&expander) } else { has(&collapser) }) =>
            {
                let want = action == ElementAction::Expand;
                if expanded == want {
                    return Ok(format!("e{id} is already {}", if want { "expanded" } else { "collapsed" }));
                }
                match self.run_named_action(&reference, is_press) {
                    Some(Ok(())) => {}
                    Some(Err(error)) => return Err(error),
                    None => return Err(unsupported()),
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
                let now = self.proxy(&reference).ok().and_then(|proxy| block_on(proxy.get_state()).ok())
                    .map(|state| state.contains(State::Expanded));
                match now {
                    Some(state) if state != want => Err(DesktopError::new(format!(
                        "pressed e{id} to {} it, but it is still {}", action.name(), if state { "expanded" } else { "collapsed" }
                    ))),
                    _ => Ok(format!("{} e{id}", action.past())),
                }
            }
            ElementAction::Expand => run(&expander),
            ElementAction::Collapse => run(&collapser),
            ElementAction::ShowMenu => run(&menu),
            ElementAction::Select if !has(&selector) && selectable_row => self.select_in_parent(&reference, id).map_err(|error| {
                if error.to_string().contains("no Selection") { unsupported() } else { error }
            }),
            ElementAction::Select => run(&selector),
            ElementAction::Increment | ElementAction::Decrement => {
                let proxy = value.ok_or_else(unsupported)?;
                let current = block_on(proxy.current_value()).unwrap_or(0.0);
                let step = block_on(proxy.minimum_increment()).ok().filter(|step| step.is_finite() && *step > 0.0).unwrap_or(1.0);
                let low = block_on(proxy.minimum_value()).unwrap_or(f64::MIN);
                let high = block_on(proxy.maximum_value()).unwrap_or(f64::MAX);
                let target = if action == ElementAction::Increment { current + step } else { current - step };
                let target = target.clamp(low.min(high), high.max(low));
                block_on(proxy.set_current_value(target))
                    .map_err(|error| self.failed(format!("{} e{id} failed: {error}", action.name())))?;
                let now = block_on(proxy.current_value()).unwrap_or(target);
                Ok(format!("{} e{id} to {}", action.past(), format!("{now:.3}").trim_end_matches('0').trim_end_matches('.')))
            }
            ElementAction::ScrollIntoView => {
                let component = self.component(&reference).ok_or_else(unsupported)?;
                match block_on(component.scroll_to(atspi::ScrollType::Anywhere)) {
                    Ok(true) => Ok(format!("{} e{id}", action.past())),
                    _ => self.bus().and_then(|_| Err(unsupported())),
                }
            }
            ElementAction::Raise => {
                crate::policy::check_foreground("bring a window to the front")?;
                let pid = self.pid_for_bus(&reference.bus);
                if pid == 0 {
                    return Err(DesktopError::new(format!("could not tell which window e{id} is in")));
                }
                self.raise_x11_window(pid)?;
                Ok(format!("{} e{id}", action.past()))
            }
            ElementAction::Confirm | ElementAction::Cancel => Err(unsupported()),
        }
    }

    fn invoke_menu(&mut self, app: &str, path: &[String]) -> Result<String> {
        self.ensure_accessibility();
        let (root, label, _) = self.find_responding(app)?;
        // The menu bar, breadth first and not too deep.
        let mut queue = vec![(root, 0usize)];
        let mut bar = None;
        while let Some((element, depth)) = (!queue.is_empty()).then(|| queue.remove(0)) {
            let (role, _) = self.role_and_name(&element);
            if role == Role::MenuBar {
                bar = Some(element);
                break;
            }
            if depth < 6 {
                queue.extend(self.children_of(&element).into_iter().take(64).map(|child| (child, depth + 1)));
            }
        }
        let mut container = bar.ok_or_else(|| {
            self.failed(format!(
                "{label} exposes no menu bar to accessibility — use press_key with the item's keyboard shortcut, or click it"
            ))
        })?;
        for (index, wanted) in path.iter().enumerate() {
            // A GTK menu lists its items under a Menu child of the item.
            let mut items: Vec<ElementRef> = Vec::new();
            for child in self.children_of(&container) {
                let (role, child_name) = self.role_and_name(&child);
                // GTK 3 gives an item that opens a submenu the role Menu too, so
                // only an unnamed Menu is the container of a level's items.
                if role == Role::Menu && index > 0 && child_name.is_empty() {
                    items.extend(self.children_of(&child));
                } else {
                    items.push(child);
                }
            }
            let named: Vec<(ElementRef, String)> =
                items.into_iter().map(|item| { let (_, name) = self.role_and_name(&item); (item, name) }).collect();
            self.bus()?;
            let names: Vec<String> = named.iter().map(|(_, name)| name.clone()).collect();
            let Some((item, title)) = named.into_iter().find(|(_, name)| menu_matches(name, wanted)) else {
                return Err(menu_missing(wanted, index.checked_sub(1).map(|parent| path[parent].as_str()), &names));
            };
            let enabled = self
                .proxy(&item)
                .ok()
                .and_then(|proxy| block_on(proxy.get_state()).ok())
                .is_none_or(|state| state.contains(State::Enabled) || state.contains(State::Sensitive));
            if !enabled {
                return Err(DesktopError::new(format!("\"{title}\" is disabled right now — nothing was chosen")));
            }
            if index + 1 == path.len() {
                return match self.run_named_action(&item, is_press) {
                    Some(Ok(())) => Ok(format!("chose {}", menu_trail(path))),
                    Some(Err(error)) => Err(error),
                    None => Err(self.failed(format!("\"{title}\" has no action to choose it"))),
                };
            }
            // Submenus usually list their items while closed; open one that does not.
            if self.children_of(&item).is_empty() {
                if let Some(Err(error)) = self.run_named_action(&item, is_press) {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            container = item;
        }
        Err(DesktopError::new("path is empty"))
    }

    fn type_text(&mut self, text: &str, element: Option<u32>) -> Result<String> {
        self.ensure_accessibility();
        // With a target element, write through AT-SPI: it does not depend on
        // which window the compositor considers focused, so it is reliable where
        // synthetic keys are not.
        if let Some(id) = element {
            let reference = self.element(id)?;
            if self.refuses_secure_input(&reference) {
                let _ = self.grab_focus(&reference);
                return Ok(super::secure_field_handback(id));
            }
            if self.insert_text(&reference, text, false).is_ok() {
                return Ok(format!("typed {} characters into e{id}", text.chars().count()));
            }
            self.bus()?;
            // Fall back to focusing and using the keyboard. Only click when
            // focus failed — clicking a focused field can move the caret.
            // On Wayland, never use coordinate clicks for native clients
            // (bounds are window-relative). XWayland still has absolute geometry.
            let focused = self.grab_focus(&reference).unwrap_or(false);
            if !focused {
                if crate::capture::on_wayland() && !self.element_is_x11_backed(&reference) {
                    return Err(DesktopError::new(format!(
                        "could not focus e{id} for typing on Wayland — click the field first, \
                         or use set_value (coordinate fallback is unsafe here)"
                    )));
                }
                let clicked = if let Ok((x, y)) = self.center(&reference) {
                    self.move_pointer_to_press(x, y)
                        .and_then(|()| self.tap_button(BUTTON_LEFT))
                        .is_ok()
                } else {
                    false
                };
                if !clicked {
                    return Err(DesktopError::new(format!(
                        "could not focus e{id} for typing — click the field first, or use set_value"
                    )));
                }
            }
            // Focus alone is not enough on native Wayland — XTEST keys never arrive.
            if crate::capture::on_wayland() && !self.element_is_x11_backed(&reference) {
                return Err(DesktopError::new(format!(
                    "type_text cannot deliver keys to native Wayland e{id} — use set_value, \
                     or focus an X11/XWayland client"
                )));
            }
        } else if crate::capture::on_wayland() && !self.focused_app_is_x11_backed() {
            return Err(DesktopError::new(
                "type_text is not supported for native Wayland apps without an element — \
                 pass an element id, use set_value, or focus an X11/XWayland client",
            ));
        }
        // Force a round trip so the server has drained anything queued, then let
        // the target settle. Some toolkits still swallow the opening character
        // under XWayland; if the first keystroke goes missing, type it twice or
        // click the field first.
        if let Ok((connection, _)) = self.x11() {
            let _ = connection.get_input_focus().and_then(|cookie| Ok(cookie.reply()));
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
        for character in text.chars() {
            self.type_char(character)?;
            // xdotool uses the same default gap; typing flat out makes some
            // toolkits coalesce or drop events.
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        Ok(format!("typed {} characters", text.chars().count()))
    }

    fn press_key(&mut self, key: &str, modifiers: &[String]) -> Result<String> {
        // XTEST reaches X11/XWayland clients only. On Wayland, allow when the
        // focused app is X11-backed (same heuristic as clicks); refuse native
        // Wayland clients rather than silently dropping keys.
        if crate::capture::on_wayland() && !self.focused_app_is_x11_backed() {
            return Err(DesktopError::new(
                "press_key is not supported for native Wayland apps — synthetic XTEST keys do not \
                 reach them. Focus an X11/XWayland client, use type_text or set_value on an \
                 element, or run under X11",
            ));
        }
        if key.is_empty() {
            return Err(DesktopError::new("missing required argument 'key'"));
        }
        let keysym = named_keysym(key).ok_or_else(|| {
            DesktopError::new(format!(
                "unsupported key '{key}' — use a single character or a named key (enter, pageup, f5, comma, numpad1, …)"
            ))
        })?;
        let (keycode, needs_shift) = self.keycode_for(keysym)?.ok_or_else(|| {
            DesktopError::new(format!("'{key}' is not on the current keyboard layout"))
        })?;

        let mut held = Vec::new();
        for modifier in modifiers {
            // `fn` has no X11 equivalent; ignore only that known no-op.
            if modifier.eq_ignore_ascii_case("fn") {
                continue;
            }
            let symbol = modifier_keysym(modifier).ok_or_else(|| {
                DesktopError::new(format!(
                    "unsupported modifier '{modifier}' — use ctrl, shift, alt, or cmd"
                ))
            })?;
            let (code, _) = self.keycode_for(symbol)?.ok_or_else(|| {
                DesktopError::new(format!(
                    "modifier '{modifier}' is not available on the current keyboard layout"
                ))
            })?;
            held.push(code);
        }
        if needs_shift {
            held.push(self.shift_keycode("key")?);
        }

        self.press_keycodes(&held)?;
        let tapped = self.key(keycode, true).and_then(|()| self.key(keycode, false));
        // Release modifiers even if the tap failed, or the session is left with
        // ctrl stuck down.
        self.release_keycodes(&held);
        tapped?;

        Ok(if modifiers.is_empty() {
            format!("pressed {key}")
        } else {
            format!("pressed {}+{key}", modifiers.join("+"))
        })
    }

    fn scroll(
        &mut self,
        direction: ScrollDirection,
        amount: i32,
        element: Option<u32>,
    ) -> Result<String> {
        self.ensure_accessibility();
        // XTEST scrolls whatever is under the real pointer, so an element
        // target means moving the pointer there first.
        let moved = element.is_some();
        if let Some(id) = element {
            // Route through point_coordinates so Wayland refuses window-relative
            // AT-SPI bounds the same way click / right_click / drag do.
            let (x, y) = self.point_coordinates(Point::Element(id))?;
            AgentCursor::shared().show(x, y);
            self.move_pointer_to_press(x, y)?;
        }
        let button = match direction {
            ScrollDirection::Up => BUTTON_SCROLL_UP,
            ScrollDirection::Down => BUTTON_SCROLL_DOWN,
            ScrollDirection::Left => BUTTON_SCROLL_LEFT,
            ScrollDirection::Right => BUTTON_SCROLL_RIGHT,
        };
        for _ in 0..amount.max(1) {
            self.tap_button(button)?;
        }
        let label = format!("scrolled {direction:?} by {amount}").to_lowercase();
        Ok(if moved { format!("{label} via cursor") } else { format!("{label} at the pointer") })
    }

    fn set_value(&mut self, element: u32, value: &str) -> Result<String> {
        self.ensure_accessibility();
        let reference = self.element(element)?;
        if self.refuses_secure_input(&reference) {
            let _ = self.grab_focus(&reference);
            return Ok(super::secure_field_handback(element));
        }
        self.insert_text(&reference, value, true).map_err(|error| {
            if self.bus().is_err() {
                return error;
            }
            DesktopError::new(format!(
                "{error} — not every toolkit allows a direct write; click e{element}, select all \
                 with press_key('a', ['ctrl']), then type_text"
            ))
        })?;
        Ok(format!("set e{element} to \"{}\"", truncate(value, 80)))
    }

    fn select_text(&mut self, element: u32, start: usize, length: Option<usize>) -> Result<String> {
        self.ensure_accessibility();
        let reference = self.element(element)?;
        let text = self.text_proxy(&reference)?;
        let total = block_on(text.character_count())
            .map_err(|error| {
                DesktopError::new(format!(
                    "could not read character count for e{element}: {error}"
                ))
            })?
            .max(0);
        let start = i32::try_from(start).unwrap_or(i32::MAX).min(total);
        let end = length
            .and_then(|count| i32::try_from(count).ok())
            .map_or(total, |count| start.saturating_add(count).min(total));

        // Replace selection 0 when one exists; otherwise create it.
        let applied = block_on(text.set_selection(0, start, end))
            .unwrap_or(false)
            || block_on(text.add_selection(start, end))
                .map_err(|error| self.failed(format!("selection failed: {error}")))?;
        if !applied {
            return Err(DesktopError::new(format!(
                "e{element} refused the selection — click it then use press_key('a', ['ctrl'])"
            )));
        }
        Ok(format!("selected {} characters in e{element}", end - start))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        char_to_keysym, match_application, modifier_keysym, named_keysym, to_xtest_coord, ElementRef, Rect, Role, State,
    };

    #[test]
    fn mixed_accessibility_listing_keeps_x11_windows_and_correct_focus() {
        let window = |pid, focused| super::super::AppInfo {
            name: "Editor".into(), id: "editor".into(), pid, windows: 1,
            frontmost: focused, title: format!("Document {pid}"),
        };
        let listing = super::format_linux_app_list(
            vec![("Editor".into(), 11), ("Panel".into(), 33)],
            vec![window(11, false), window(22, true)],
        );
        assert_eq!(listing.matches("pid=11").count(), 1, "{listing}");
        assert!(listing.contains("pid=22  windows=1  FRONTMOST"), "{listing}");
        assert!(listing.contains("Panel  [a11y]  pid=33"), "{listing}");
        assert_eq!(listing.matches("FRONTMOST").count(), 1, "{listing}");
        let headless = super::format_linux_app_list(vec![("Panel".into(), 33)], vec![]);
        assert_eq!(headless, "Panel  [a11y]  pid=33");
        let unknown = super::format_linux_app_list(vec![("Unknown".into(), 0)], vec![window(22, false)]);
        assert!(unknown.contains("pid=22"));

        // A pid-less bus entry with the focused app's name must not take a
        // second marker from the window line that stays listed.
        let pidless = super::format_linux_app_list(vec![("Editor".into(), 0)], vec![window(22, true)]);
        assert_eq!(pidless.matches("FRONTMOST").count(), 1, "{pidless}");
        assert!(pidless.starts_with("Editor  [editor]  pid=22"), "{pidless}");

        // The duplicate-instance note stays after every app line.
        let twins = super::format_linux_app_list(
            vec![("Panel".into(), 33), ("Zeta".into(), 55)],
            vec![window(22, false), window(44, false)],
        );
        let last = twins.lines().last().unwrap_or_default();
        assert!(last.starts_with("note: 2 instances of Editor"), "{twins}");
        assert_eq!(twins.lines().filter(|line| line.starts_with("note: ")).count(), 1, "{twins}");
    }

    #[test]
    fn latin1_characters_map_to_themselves() {
        assert_eq!(char_to_keysym('a'), 0x61);
        assert_eq!(char_to_keysym(' '), 0x20);
        assert_eq!(char_to_keysym('ÿ'), 0xff);
    }

    #[test]
    fn xtest_coords_reject_non_finite_and_out_of_range() {
        assert_eq!(to_xtest_coord(12.9, "x").unwrap(), 12);
        assert!(to_xtest_coord(f64::NAN, "x").is_err());
        assert!(to_xtest_coord(40_000.0, "x").is_err());
        assert!(to_xtest_coord(-40_000.0, "y").is_err());
    }

    #[test]
    fn other_characters_use_the_unicode_keysym_range() {
        // Without this, emoji and CJK would silently fail to type.
        assert_eq!(char_to_keysym('€'), 0x0100_0000 + 0x20ac);
        assert_eq!(char_to_keysym('日'), 0x0100_0000 + 0x65e5);
    }

    #[test]
    fn named_keys_cover_what_the_tool_advertises() {
        assert_eq!(named_keysym("return"), Some(0xff0d));
        assert_eq!(named_keysym("Escape"), Some(0xff1b));
        assert_eq!(named_keysym("nonsense"), None);
        assert_eq!(named_keysym("pageup"), Some(0xff55));
        assert_eq!(named_keysym("f13"), Some(0xffca));
        assert_eq!(named_keysym("f20"), Some(0xffd1));
        assert_eq!(named_keysym("numpad7"), Some(0xffb7));
        assert_eq!(named_keysym("numpadenter"), Some(0xff8d));
        assert_eq!(named_keysym("comma"), Some(0x2c));
        assert_eq!(named_keysym("{"), Some(0x7b));
    }

    #[test]
    fn cmd_maps_to_super_like_the_windows_backend() {
        assert_eq!(modifier_keysym("cmd"), modifier_keysym("super"));
        assert_eq!(modifier_keysym("ctrl"), Some(0xffe3));
        assert_eq!(modifier_keysym("fn"), None);
    }

    #[test]
    fn match_application_prefers_pid_and_rejects_ambiguous_names() {
        let a = (
            ElementRef {
                bus: ":1.1".into(),
                path: "/a".into(),
            },
            "Terminal".into(),
            11,
        );
        let b = (
            ElementRef {
                bus: ":1.2".into(),
                path: "/b".into(),
            },
            "Terminal".into(),
            22,
        );
        let apps = vec![a.clone(), b.clone()];
        let by_pid = match_application(&apps, "22").expect("pid");
        assert_eq!(by_pid.2, 22);
        let err = match_application(&apps, "Terminal").unwrap_err().0;
        assert!(err.contains("pids"), "{err}");
    }

    /// One element of a made-up app, by its path of child indexes.
    #[derive(Clone, Copy)]
    struct Item {
        role: Role,
        count: i32,
        rect: Rect,
        showing: bool,
        columns: i32,
        /// Its parent answers with a null child.
        null: bool,
        /// It answers nothing at all.
        dead: bool,
    }

    const VIEW: Rect = (0, 0, 1000, 700);

    fn item(role: Role, count: i32, rect: Rect) -> Item {
        let showing = rect.0 < 1000 && rect.0 + rect.2 > 0 && rect.1 < 700 && rect.1.saturating_add(rect.3) > 0;
        Item { role, count, rect, showing, columns: 0, null: false, dead: false }
    }

    /// A row that is hidden without saying where it is, as on GTK3.
    fn lost(role: Role) -> Item {
        Item { showing: false, ..item(role, 0, (i32::MIN, i32::MIN, 1000, 20)) }
    }

    /// Reads `app` with `walk` over a bus of its own, and returns what the
    /// walk came to and how many calls the app got. `None` without a
    /// dbus-daemon to run.
    fn read_app(app: fn(&[usize]) -> Item, max_depth: usize, max_elements: usize) -> Option<(super::Walk, usize)> {
        read_app_with(app, max_depth, max_elements, false)
    }

    fn read_app_with(app: fn(&[usize]) -> Item, max_depth: usize, max_elements: usize, offscreen: bool) -> Option<(super::Walk, usize)> {
        // Not `linux_bus::block_on`: the made-up app may idle, which must not
        // close the connection of a test running beside this one.
        use futures_lite::{StreamExt as _, future::block_on};
        use std::io::{BufRead as _, BufReader};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zbus::zvariant::{ObjectPath, Value};

        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .inspect_err(|error| eprintln!("skipped, no dbus-daemon: {error}"))
            .ok()?;
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap()).read_line(&mut address).unwrap();
        let server = block_on(async {
            let bus = zbus::connection::Builder::address(address.trim()).unwrap().max_queued(100_000);
            bus.name("org.a11y.atspi.Registry").unwrap().build().await.unwrap()
        });
        let bus = server.unique_name().unwrap().to_string();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let mut requests = zbus::MessageStream::from(&server);
        let (counted, own) = (calls.clone(), bus.clone());
        std::thread::spawn(move || {
            block_on(async {
                while let Some(Ok(message)) = requests.next().await {
                    let header = message.header();
                    let (Some(path), Some(member)) = (header.path(), header.member()) else { continue };
                    if message.message_type() != zbus::message::Type::MethodCall {
                        continue;
                    }
                    let Some(place) = path.strip_prefix("/app") else {
                        // The registry's own root, read while connecting.
                        let _ = match member.as_str() {
                            "GetChildren" => server.reply(&header, &Vec::<(String, ObjectPath)>::new()).await,
                            _ => server.reply_error(&header, "org.freedesktop.DBus.Error.Failed", &"no").await,
                        };
                        continue;
                    };
                    counted.fetch_add(1, Ordering::SeqCst);
                    let place: Vec<usize> = place.split('/').filter(|part| !part.is_empty()).map(|part| part.parse().unwrap()).collect();
                    let it = app(&place);
                    let child = |index: i32| {
                        let null = index >= it.count || app(&[&place[..], &[index as usize]].concat()).null;
                        let path = if null { "/org/a11y/atspi/null".to_string() } else { format!("{path}/{index}") };
                        (own.clone(), ObjectPath::try_from(path).unwrap())
                    };
                    let name = if it.role == Role::Panel { String::new() } else { format!("{:?} {}", it.role, place.last().unwrap_or(&0)) };
                    let body = message.body();
                    let _ = match member.as_str() {
                        _ if it.dead => server.reply_error(&header, "org.freedesktop.DBus.Error.UnknownObject", &"gone").await,
                        "Get" => match body.deserialize::<(String, String)>().unwrap().1.as_str() {
                            "Name" => server.reply(&header, &Value::from(name)).await,
                            "ChildCount" => server.reply(&header, &Value::from(it.count)).await,
                            "NColumns" if it.columns > 0 => server.reply(&header, &Value::from(it.columns)).await,
                            _ => server.reply_error(&header, "org.freedesktop.DBus.Error.InvalidArgs", &"no").await,
                        },
                        "GetRole" => server.reply(&header, &(it.role as u32)).await,
                        "GetState" => server.reply(&header, &vec![u32::from(it.showing) << (State::Showing as u64).trailing_zeros(), 0]).await,
                        "GetExtents" => server.reply(&header, &(it.rect,)).await,
                        "GetChildren" if it.count > 65_536 => panic!("asked for {} children at once", it.count),
                        "GetChildren" => server.reply(&header, &(0..it.count).map(child).collect::<Vec<_>>()).await,
                        "GetChildAtIndex" => server.reply(&header, &(child(body.deserialize().unwrap()),)).await,
                        _ => server.reply_error(&header, "org.freedesktop.DBus.Error.Failed", &"no").await,
                    };
                }
            });
        });
        let accessibility = super::Bus::at(address.trim()).unwrap();
        let mut desktop = super::LinuxDesktop { accessibility: Some(accessibility), x11: None, registry: Default::default(), snapshot_app: None, silent: Default::default(), patience: super::linux_bus::PATIENCE };
        let options = super::StateOptions { max_depth, max_elements, offscreen, ocr: super::OcrMode::Never };
        let mut walk = super::Walk::new(options, true);
        calls.store(0, Ordering::SeqCst);
        desktop.walk(&mut walk, &ElementRef { bus, path: "/app".into() }, None, 0, None, false);
        let _ = daemon.kill();
        let _ = daemon.wait();
        Some((walk, calls.load(Ordering::SeqCst)))
    }

    /// The rows of `walk` that mention `what`.
    fn listed(walk: &super::Walk, what: &str) -> usize {
        walk.rows.iter().map(|row| row.matches(what).count()).sum()
    }

    /// app > window > the shapes under test.
    fn window(place: &[usize], count: i32) -> Option<Item> {
        match place.len() {
            0 => Some(item(Role::Application, 1, VIEW)),
            1 => Some(item(Role::Frame, count, VIEW)),
            _ => None,
        }
    }

    #[test]
    fn a_wide_sheet_or_strip_is_not_read_to_its_right_edge() {
        fn sheet(place: &[usize]) -> Item {
            window(place, 1).unwrap_or_else(|| match place[2..] {
                [] => Item { columns: 16_384, ..item(Role::Table, i32::MAX, VIEW) },
                [cell, ..] => item(Role::TableCell, 0, ((cell % 16_384) as i32 * 90, (cell / 16_384) as i32 * 20, 90, 20)),
            })
        }
        fn strips(place: &[usize]) -> Item {
            window(place, 20).unwrap_or_else(|| match place[2..] {
                [] => item(Role::List, 5000, (0, place[1] as i32 * 30, 1000, 20)),
                [cell, ..] => item(Role::ListItem, 0, (cell as i32 * 90, place[1] as i32 * 30, 90, 20)),
            })
        }
        let Some((walk, _)) = read_app_with(sheet, 18, 300, true) else { return };
        assert_eq!((walk.visited, listed(&walk, "truncated at 300")), (300, 1));
        for max_elements in [800, 5000] {
            let Some((walk, calls)) = read_app(sheet, 18, max_elements) else { return };
            assert_eq!(listed(&walk, "\"TableCell "), 12, "{:?}", walk.rows);
            assert_eq!(walk.skipped, i32::MAX as usize - 12);
            assert!(calls < 250, "{calls} calls for one sheet");
            let Some((walk, calls)) = read_app(strips, 18, max_elements) else { return };
            assert_eq!(listed(&walk, "ListItem \""), 20 * 12);
            assert!(calls < 20 * 200, "{calls} calls for 20 strips");
        }
    }

    #[test]
    fn a_table_somewhat_wider_than_its_window_lists_every_visible_row() {
        fn table(place: &[usize]) -> Item {
            window(place, 1).unwrap_or_else(|| match place[2..] {
                [] => Item { columns: 40, ..item(Role::Table, 40 * 200, VIEW) },
                [cell, ..] => item(Role::TableCell, 0, ((cell % 40) as i32 * 90, (cell / 40) as i32 * 20 - 1000, 90, 20)),
            })
        }
        let Some((walk, _)) = read_app(table, 18, 800) else { return };
        assert_eq!(walk.rows.iter().filter(|row| row.contains("TableCell")).count(), 35);
        assert_eq!(walk.skipped, 40 * 200 - 35 * 12);
    }

    #[test]
    fn children_past_max_depth_are_not_fetched() {
        fn deep(place: &[usize]) -> Item {
            window(place, 1).unwrap_or_else(|| match place[2..] {
                [] => item(Role::List, i32::MAX, VIEW),
                [row, ..] => item(Role::ListItem, 0, (0, (row as i32).saturating_mul(20), 1000, 20)),
            })
        }
        let Some((walk, calls)) = read_app(deep, 2, 800) else { return };
        assert_eq!((walk.visited, walk.rows.len()), (3, 3));
        assert!(calls < 40, "{calls} calls");
    }

    #[test]
    fn a_failed_search_under_a_header_leaves_room_for_what_follows() {
        fn table(place: &[usize]) -> Item {
            window(place, 2).unwrap_or_else(|| match (place[1], &place[2..]) {
                (0, []) => Item { columns: 1, ..item(Role::Table, 5001, VIEW) },
                (0, [0, ..]) => item(Role::TableColumnHeader, 0, (0, 0, 1000, 20)),
                (0, _) => lost(Role::TableCell),
                (_, []) => item(Role::Panel, 10, VIEW),
                _ => item(Role::Button, 0, (5, 5, 50, 20)),
            })
        }
        let Some((walk, _)) = read_app(table, 18, 800) else { return };
        assert_eq!(listed(&walk, "Button \""), 10, "{:?}", walk.rows);
        assert_eq!(walk.skipped, 5000);
    }

    #[test]
    fn every_list_of_a_read_searches_on_one_allowance() {
        // Headers in view over rows that are nowhere, forty times.
        fn tables(place: &[usize]) -> Item {
            window(place, 40).unwrap_or_else(|| match place[2..] {
                [] => Item { columns: 1, ..item(Role::Table, 5001, VIEW) },
                [0, ..] => item(Role::TableColumnHeader, 0, (0, 0, 1000, 20)),
                _ => lost(Role::TableCell),
            })
        }
        let Some((walk, _)) = read_app(tables, 18, 800) else { return };
        assert_eq!(listed(&walk, "TableColumnHeader \""), 40);
        assert_eq!(walk.skipped, 40 * 5000);
        assert!(walk.looks < super::Walk::new(walk.options, true).looks, "searches draw on the walk's allowance");
    }

    #[test]
    fn an_element_that_answers_nothing_is_not_visible() {
        let gone = super::Node { name: String::new(), role: Role::Invalid, count: None, children: None, state: None, window: None, screen: None };
        let view = super::View::of(Some(VIEW), Some(VIEW), None, false);
        assert_eq!(gone.look(&view, None), super::Look::Hidden(super::Place::Unknown));
    }

    #[test]
    fn null_and_dead_children_are_passed_over() {
        fn list(place: &[usize], odd: fn(usize) -> bool, dead: bool, by: i32) -> Item {
            window(place, 1).unwrap_or_else(|| match place[2..] {
                [] => item(Role::List, 1000, VIEW),
                [row, ..] => {
                    let odd = odd(row);
                    Item { null: odd && !dead, dead: odd && dead, ..item(Role::ListItem, 0, (0, row as i32 * 20 - by, 1000, 20)) }
                }
            })
        }
        let apps: [(fn(&[usize]) -> Item, usize); 4] = [
            (|place| list(place, |row| row % 7 == 5, false, 0), 30),
            (|place| list(place, |row| row % 7 == 5, true, 0), 30),
            (|place| list(place, |row| row % 7 == 5, false, 10_000), 30),
            (|place| list(place, |row| row % 7 == 5, true, 10_000), 30),
        ];
        for (at, (app, rows)) in apps.into_iter().enumerate() {
            let Some((walk, calls)) = read_app(app, 18, 800) else { return };
            assert_eq!(listed(&walk, "ListItem \""), rows, "app {at}: {:?}", walk.rows);
            assert!(calls < 1500, "app {at}: {calls} calls");
        }
    }
}
