//! Agent-owned Chrome tabs, via the MT Code Chrome extension.
//!
//! A tab becomes the agent's either by being opened (`open_tab`) or by being
//! adopted from the user on request (`use_tab`). Adopted tabs are released, not
//! closed, on cleanup — the extension tracks the difference.
//!
//! Chrome owns the lifetime of a native messaging host: it spawns the host when
//! the extension connects and speaks 4-byte-length-prefixed JSON over that
//! process's stdio. The MCP server is a different process with its own
//! lifetime, so the two are joined by a local socket:
//!
//! ```text
//!   Chrome ──stdio(length-prefixed)──▶ `munim-computer-use native-host`
//!                                          │ local socket
//!                                          ▼
//!                                    MCP server (this process)
//! ```
//!
//! This mirrors the macOS Swift bridge exactly, including the wire messages, so
//! one extension build serves all three platforms. The first live server binds
//! the socket and owns the extension; later servers share it through the
//! owner's `.rpc` endpoint, each with its own client id and tabs.

use base64::Engine as _;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::path::PathBuf;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use interprocess::local_socket::{ListenerOptions, SendHalf, Stream};
#[cfg(unix)]
use interprocess::local_socket::{GenericFilePath, ToFsName};
#[cfg(windows)]
use interprocess::local_socket::{GenericNamespaced, ToNsName};
// Imported anonymously: the traits share their names with the enums above.
use interprocess::local_socket::traits::{Listener as _, Stream as _};
use serde_json::{Value, json};

use crate::bridge_diag::{self, OwnerRecord};

/// Timeout for extension replies; a stuck call must not wedge a turn.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a call made while the bridge is starting up waits for the
/// extension to connect before it is answered with the startup error (#91).
const STARTUP_WAIT: Duration = Duration::from_secs(10);
const STARTUP_GRACE: Duration = Duration::from_secs(bridge_diag::STARTUP_GRACE_SECS);
/// Tabs survive a server restart, but the session that opened them does not.
const TABS_AFTER_RESTART: &str = "If this server or the bridge owner restarted, tabs opened before it are still \
     open but may no longer belong to this session: browser_list_tabs with all=true lists them, and \
     browser_use_tab takes one back instead of opening the page again";

fn new_browser_client_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("mcp-{nanos}-{}", std::process::id())
}

/// User-private filesystem socket (Unix) or user-scoped named pipe (Windows).
/// Abstract / global names are intentionally avoided — they have no ownership.
#[cfg(unix)]
fn bridge_socket_path() -> Option<PathBuf> {
    // The directory comes from the identity (`name` / `bridgeSocket`), so an app
    // embedding this server gets its own bridge. Fail closed below if the
    // directory cannot be claimed as private.
    let (dir, file) = crate::identity::get().bridge_socket_path();

    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    // `create_dir_all` / `metadata` / `set_permissions` follow symlinks. A
    // pre-planted `/tmp/munim-computer-use-{uid}` → victim-dir symlink would let us
    // chmod someone else's directory and drop `bridge.sock` there. Reject
    // symlinks via `symlink_metadata` before and after create.
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            eprintln!("munim-computer-use: bridge dir is a symlink; refusing");
            return None;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Err(error) = std::fs::create_dir_all(&dir) {
                eprintln!("munim-computer-use: bridge dir create failed: {error}");
                return None;
            }
        }
        Err(error) => {
            eprintln!("munim-computer-use: bridge dir metadata failed: {error}");
            return None;
        }
    }

    let metadata = match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            eprintln!("munim-computer-use: bridge dir became a symlink; refusing");
            return None;
        }
        Ok(metadata) => metadata,
        Err(error) => {
            eprintln!("munim-computer-use: bridge dir metadata failed: {error}");
            return None;
        }
    };
    if !metadata.is_dir() {
        eprintln!("munim-computer-use: bridge path is not a directory");
        return None;
    }
    if metadata.uid() != unsafe { libc::getuid() } {
        eprintln!("munim-computer-use: bridge dir not owned by current user");
        return None;
    }
    if let Err(error) = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)) {
        eprintln!("munim-computer-use: bridge dir chmod failed: {error}");
        return None;
    }
    // Re-check mode after chmod — refuse a sticky/world-writable directory.
    let mode = match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            eprintln!("munim-computer-use: bridge dir became a symlink after chmod; refusing");
            return None;
        }
        Ok(metadata) => metadata.mode() & 0o777,
        Err(error) => {
            eprintln!("munim-computer-use: bridge dir re-stat failed: {error}");
            return None;
        }
    };
    if mode != 0o700 {
        eprintln!("munim-computer-use: bridge dir mode {mode:o} is not 0700");
        return None;
    }
    Some(dir.join(file))
}

#[cfg(windows)]
fn bridge_pipe_name() -> String {
    // Named-pipe namespace is global; the identity embeds the username so
    // sessions do not collide, and its name so embedders do not either.
    crate::identity::get().bridge_pipe_name()
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Why a browser call got no answer from the extension.
#[derive(Debug)]
enum CallError {
    /// The extension answered with an error (no such tab, a blocked site, ...).
    Extension(String),
    /// Nothing answered in time.
    Timeout(String),
    /// A link on the way to Chrome is down.
    Link(Link),
}

/// The links a browser call crosses: a peer MCP server ─rpc─▶ the bridge owner
/// ─local socket─▶ Chrome's native host ─stdio─▶ the extension. Each variant
/// names the one that failed, so the error can say what to do about it (#28).
#[derive(Debug, Clone, PartialEq)]
enum Link {
    /// This server owns the bridge, but no native host is connected to it.
    NoHost,
    /// The native host disconnected while the call was waiting.
    HostDropped,
    /// Writing the request failed (to the native host, or to the owner).
    WriteFailed(String),
    /// This server is a peer and its connection to the owner closed.
    OwnerGone,
    /// This server is a peer and the owner could not reach Chrome: the owner's
    /// own account, with its pid and version when it is new enough to send them.
    Owner { kind: String, pid: Option<u64>, version: Option<String>, detail: String },
}

impl Link {
    /// Wire name, sent to peers along with an owner's link errors.
    fn kind(&self) -> &str {
        match self {
            Link::NoHost => "no_host",
            Link::HostDropped => "host_dropped",
            Link::WriteFailed(_) => "write_failed",
            Link::OwnerGone => "owner_gone",
            Link::Owner { kind, .. } => kind,
        }
    }
}

type Waiter = SyncSender<Result<Value, CallError>>;

/// Native host connections an owner has accepted, for error messages.
#[derive(Default)]
struct HostHistory {
    connections: u32,
    /// When the latest one connected or disconnected.
    changed_at: Option<Instant>,
}

/// State shared by the MCP thread and the bridge threads. A process is either
/// the owner (it holds the native host connection and serves peers over RPC)
/// or a peer (it forwards every call to the owner); it can switch from peer to
/// owner when the previous owner exits.
struct Hub {
    /// Owner: writer to the native host, once the extension connects.
    extension: Mutex<Option<SendHalf>>,
    /// Owner: calls waiting for an extension reply, keyed by wire id. Peer
    /// calls go through here too, re-numbered, so ids never collide.
    pending: Mutex<HashMap<u64, Waiter>>,
    /// Peer: writer to the owner's RPC endpoint.
    rpc: Mutex<Option<SendHalf>>,
    rpc_pending: Mutex<HashMap<u64, Waiter>>,
    next_id: AtomicU64,
    /// Owner: when this process took the bridge.
    owned_since: Mutex<Option<Instant>>,
    host: Mutex<HostHistory>,
    /// Owner: whether peers can reach it right now.
    peer_endpoint: AtomicBool,
    /// Not yet joined: why the last attempt to reach the owner failed.
    join_error: Mutex<Option<String>>,
    /// When this server started its owner election; never for a hub that
    /// runs none (tests), which has no link to wait for.
    started: Mutex<Option<Instant>>,
    /// Peer: the owner it reaches Chrome through, when its record said.
    owner_pid: Mutex<Option<u32>>,
    /// Peer: when its owner exited, and which pid that was, until this server
    /// joins the next owner or takes the bridge itself (#116).
    owner_left: Mutex<Option<(Instant, Option<u32>)>>,
    /// Counts the links to Chrome this server has had, so a call can wait for
    /// a new one rather than the one that just failed it.
    links: AtomicU64,
}

impl Hub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            extension: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            rpc: Mutex::new(None),
            rpc_pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            owned_since: Mutex::new(None),
            host: Mutex::new(HostHistory::default()),
            peer_endpoint: AtomicBool::new(false),
            join_error: Mutex::new(None),
            started: Mutex::new(None),
            owner_pid: Mutex::new(None),
            owner_left: Mutex::new(None),
            links: AtomicU64::new(0),
        })
    }

    /// Peer: the owner it reached Chrome through exited this long ago (and
    /// which pid that was), and this server has neither joined the next owner
    /// nor taken the bridge yet. Survivors re-elect within a second and Chrome
    /// reconnects within seconds more, so nothing is wrong in this window.
    fn handing_over(&self) -> Option<(Duration, Option<u32>)> {
        let (at, pid) = (*lock(&self.owner_left))?;
        let since = at.elapsed();
        (since < STARTUP_GRACE && !self.connected()).then_some((since, pid))
    }

    /// Owner: how long ago it took the bridge, while Chrome has not connected
    /// to it yet and it is recent enough that the extension's own retries
    /// have not run out. Nothing is wrong in that window (#91).
    fn starting_up(&self) -> Option<Duration> {
        let since = (*lock(&self.owned_since))?.elapsed();
        (since < STARTUP_GRACE && lock(&self.host).connections == 0).then_some(since)
    }

    /// A call that finds no link while this server is starting up waits a
    /// little for one, so the first call after a restart does not fail on a
    /// connection that is a few seconds away.
    /// The same holds right after the owner exits: a call made while the
    /// bridge changes hands waits for the next owner instead of failing (#116).
    fn await_startup(&self) {
        let fresh = if self.owns_bridge() {
            self.starting_up().is_some()
        } else {
            lock(&self.started).is_some_and(|at| at.elapsed() < STARTUP_GRACE) || self.handing_over().is_some()
        };
        if fresh {
            wait_until(STARTUP_WAIT, || self.connected());
        }
    }

    fn connected(&self) -> bool {
        self.rpc.lock().is_ok_and(|guard| guard.is_some())
            || self.extension.lock().is_ok_and(|guard| guard.is_some())
    }

    fn has_rpc(&self) -> bool {
        self.rpc.lock().is_ok_and(|guard| guard.is_some())
    }

    /// A new link to Chrome is up: this peer joined an owner, or Chrome's
    /// native host connected to this owner.
    fn link_up(&self) {
        self.links.fetch_add(1, Ordering::Relaxed);
    }

    fn call(&self, command: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        if !self.has_rpc() {
            return self.direct_call(command, params, timeout);
        }
        let link = self.links.load(Ordering::Relaxed);
        match self.call_owner(command, params.clone(), timeout) {
            // The owner never got the request: it had exited, or its end was
            // closing. Nothing ran, so send it on to the next owner (#116).
            Err(_undelivered) => {
                self.await_new_link(link);
                self.call_after_handover(command, params, timeout)
            }
            // The owner took the request and exited before answering, so it
            // may have reached Chrome. A call that only looks is sent again
            // once the bridge is back; anything else is reported, but only
            // after the bridge is back, so the check it asks for works (#116).
            Ok(Err(CallError::Link(Link::OwnerGone))) => {
                self.await_new_link(link);
                if safe_to_repeat(command) && self.connected() {
                    return self.call_after_handover(command, params, timeout);
                }
                Err(CallError::Link(Link::OwnerGone))
            }
            Ok(outcome) => outcome,
        }
    }

    /// Peer: one request to the owner, or the link error if it was never sent.
    fn call_owner(&self, command: &str, params: Value, timeout: Duration) -> Result<Result<Value, CallError>, Link> {
        // The owner applies its own timeout first; wait a little longer so
        // its error, which says what actually went wrong, reaches us.
        self.try_send(&self.rpc, &self.rpc_pending, command, params, timeout + Duration::from_secs(5),
            Some(timeout), Link::OwnerGone)
    }

    /// A call sent again after the owner left: through whichever link this
    /// server has now, once, with no further retry.
    fn call_after_handover(&self, command: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        if self.has_rpc() {
            return self.call_owner(command, params, timeout).unwrap_or_else(|link| Err(CallError::Link(link)));
        }
        self.direct_call(command, params, timeout)
    }

    /// Wait, within STARTUP_WAIT, for a link other than the one numbered
    /// `before` to come up.
    fn await_new_link(&self, before: u64) {
        wait_until(STARTUP_WAIT, || self.connected() && self.links.load(Ordering::Relaxed) != before);
    }

    fn direct_call(&self, command: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let mut timeout = timeout;
        // A peer's call reaching an owner that only just took the bridge waits
        // for Chrome, within the call's own time, so the peer's wait holds.
        if lock(&self.extension).is_none() && self.starting_up().is_some() {
            let waited = wait_until(STARTUP_WAIT.min(timeout / 2), || lock(&self.extension).is_some());
            timeout = timeout.saturating_sub(waited);
        }
        self.try_send(&self.extension, &self.pending, command, params, timeout, None, Link::NoHost)
            .unwrap_or_else(|link| Err(CallError::Link(link)))
    }

    /// Write one request to `writer` and wait for the reply routed to its id.
    /// Readers clear the writer before failing `pending`, so a request either
    /// sees no writer or is failed by the drain; it is never stranded.
    /// `owner_wait` goes to a bridge owner with a peer's request: how long the
    /// owner should wait for the extension on the peer's behalf (#103).
    /// The outer error is a request that was never written: only that one is
    /// certain not to have reached Chrome.
    #[allow(clippy::too_many_arguments)]
    fn try_send(
        &self,
        writer: &Mutex<Option<SendHalf>>,
        pending: &Mutex<HashMap<u64, Waiter>>,
        command: &str,
        params: Value,
        timeout: Duration,
        owner_wait: Option<Duration>,
        gone: Link,
    ) -> Result<Result<Value, CallError>, Link> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (waiter, reply) = sync_channel(1);
        lock(pending).insert(id, waiter);
        let mut request = json!({ "id": id, "command": command, "params": params });
        if let Some(wait) = owner_wait {
            request["timeoutMs"] = json!(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
        }
        let written = {
            let mut guard = lock(writer);
            match guard.as_mut() {
                None => Err(gone),
                Some(stream) => write_message(stream, &request)
                    .map_err(|error| Link::WriteFailed(error.to_string())),
            }
        };
        if let Err(link) = written {
            lock(pending).remove(&id);
            return Err(link);
        }
        Ok(match reply.recv_timeout(timeout) {
            Ok(outcome) => outcome,
            Err(_) => {
                lock(pending).remove(&id);
                Err(CallError::Timeout(timeout_message(command, timeout)))
            }
        })
    }

    fn owns_bridge(&self) -> bool {
        lock(&self.owned_since).is_some()
    }

    /// This owner, as `bridge-owner.json` and the `bridge_status` reply say it.
    fn owner_record(&self) -> OwnerRecord {
        let started_unix = lock(&self.owned_since)
            .map_or(0, |at| bridge_diag::unix_now().saturating_sub(at.elapsed().as_secs()));
        OwnerRecord {
            pid: std::process::id(),
            version: VERSION.into(),
            exe: bridge_diag::current_exe(),
            started_unix,
            extension_connected: lock(&self.extension).is_some(),
            host_connections: lock(&self.host).connections,
            peer_endpoint: self.peer_endpoint.load(Ordering::Relaxed),
            context: bridge_diag::this_context(),
        }
    }

    /// Rewrite `bridge-owner.json` after anything it reports changes.
    fn record_owner(&self) {
        if self.owns_bridge() {
            bridge_diag::write_owner_record(&self.owner_record());
        }
    }

    /// What the owner knows about its native host connections.
    fn host_history(&self) -> String {
        let since = lock(&self.owned_since).map(|at| ago(at.elapsed())).unwrap_or_else(|| "?".into());
        let host = lock(&self.host);
        match (host.connections, host.changed_at) {
            (0, _) | (_, None) => format!("none has connected since it took the bridge {since} ago"),
            (count, Some(at)) => format!(
                "the last one disconnected {} ago, after {count} connection{} since it took the bridge {since} ago",
                ago(at.elapsed()),
                if count == 1 { "" } else { "s" }
            ),
        }
    }

    /// An owner's account of a link error, sent to the peer whose call it was.
    fn owner_detail(&self, link: &Link) -> String {
        match link {
            Link::NoHost => format!("Chrome's native host is not connected to it — {}", self.host_history()),
            Link::HostDropped => "Chrome's native host disconnected from it while the call was waiting".into(),
            Link::WriteFailed(error) => format!("it could not write to Chrome's native host: {error}"),
            Link::OwnerGone | Link::Owner { .. } => format!("{link:?}"),
        }
    }

    /// The tool error for a failed browser call. Extension errors pass through;
    /// a link error says which link broke, who holds it, and what to do next.
    fn explain(&self, command: &str, args: &Value, error: CallError) -> String {
        let link = match error {
            CallError::Extension(message) | CallError::Timeout(message) => return message,
            CallError::Link(link) => link,
        };
        let me = std::process::id();
        let (what, next) = match &link {
            // #118: Chrome closed is not a broken bridge.
            Link::NoHost if self.owns_bridge() && browser_closed() => (
                format!("this MCP server (pid {me}) owns the browser bridge, but {BROWSER_CLOSED}"),
                format!("{OPEN_CHROME}. {DESKTOP_MEANWHILE}"),
            ),
            Link::NoHost if self.starting_up().is_some() => (
                format!(
                    "this MCP server (pid {me}) took the browser bridge {} ago, and Chrome's extension has not \
                     connected to it yet",
                    ago(self.starting_up().unwrap_or_default())
                ),
                format!(
                    "this is expected right after a server starts or restarts: the extension reconnects on its own, \
                     at the latest about a minute after the bridge changed hands. Wait 30 seconds and retry; \
                     browser_list_tabs shows when it is back. Do not end processes or reload the extension for \
                     this. If it still fails after a minute, {CHECK_HOST}. {TABS_AFTER_RESTART}. {DESKTOP_MEANWHILE}"
                ),
            ),
            Link::NoHost if self.owns_bridge() => {
                let what = format!(
                    "this MCP server (pid {me}) owns the browser bridge, but Chrome's native host is not connected \
                     to it — {}",
                    self.host_history()
                );
                let next = match extension_problem() {
                    Some((said, step)) => format!("{said}, so {step}. {CHECK_HOST}. {DESKTOP_MEANWHILE}"),
                    None => format!(
                        "{PROFILE_CHOOSER}. Otherwise the extension is installed, so Chrome reconnects within a \
                         minute on its own, and reloading it at chrome://extensions reconnects at once. {CHECK_HOST}. \
                         {DESKTOP_MEANWHILE}"
                    ),
                };
                (what, next)
            }
            Link::NoHost => match self.handing_over() {
                Some((since, left)) => (
                    format!(
                        "this MCP server (pid {me}) reached Chrome through another MCP server{} that owned the \
                         browser bridge, and that server exited {} ago. The bridge is changing hands: the MCP \
                         servers still running elect a new owner, and Chrome's extension reconnects to it",
                        left.map(|pid| format!(" (pid {pid})")).unwrap_or_default(),
                        ago(since)
                    ),
                    format!(
                        "this is expected and settles on its own within seconds, so {HANDOVER_RETRY}. If it still \
                         fails after a minute, {CHECK_HOST}. {DESKTOP_MEANWHILE}"
                    ),
                ),
                None => self.not_joined(),
            },
            Link::HostDropped => (
                format!(
                    "Chrome's native host disconnected from this MCP server (pid {me}), which owns the browser \
                     bridge, while the call was waiting (the extension was reloaded or updated, or Chrome stopped \
                     the host)"
                ),
                format!("{RETRY_ONCE}. If it keeps failing, {CHECK_HOST}"),
            ),
            Link::WriteFailed(error) => (
                format!("this MCP server (pid {me}) could not pass the call on toward Chrome: {error}"),
                format!("{RETRY_ONCE}. If it keeps failing, {CHECK_HOST}"),
            ),
            Link::OwnerGone => {
                let left = (*lock(&self.owner_left)).and_then(|(_, pid)| pid);
                let what = format!(
                    "this MCP server (pid {me}) reached Chrome through another MCP server{} that owned the browser \
                     bridge, and that server exited while the call was waiting for Chrome",
                    left.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
                );
                // `call` waits for the next link before it reports this.
                let now = if self.owns_bridge() {
                    Some("this server has taken the bridge over".to_string())
                } else {
                    (*lock(&self.owner_pid)).map(|pid| format!("this server now reaches Chrome through pid {pid}"))
                };
                if self.connected() {
                    (
                        format!("{what}. The bridge is back: {}", now.unwrap_or_else(|| "this server has joined \
                             the next owner".into())),
                        "the interrupted action may or may not have happened. Check with browser_snapshot (the \
                         bridge answers again) before repeating anything that is not safe to repeat. Do not end \
                         processes or reload the extension for this"
                            .to_string(),
                    )
                } else {
                    (
                        format!(
                            "{what}. The bridge is changing hands: the MCP servers still running elect a new owner, \
                             and Chrome's extension reconnects to it"
                        ),
                        format!(
                            "this is expected and settles on its own within seconds, so {HANDOVER_RETRY}. The \
                             interrupted action may or may not have happened: check with browser_snapshot before \
                             repeating anything that is not safe to repeat"
                        ),
                    )
                }
            }
            Link::Owner { kind, pid, version, detail } => {
                let owner = pid.map_or_else(|| "another MCP server".to_string(), |pid| format!("pid {pid}"));
                let build = match version {
                    Some(version) if version != VERSION => {
                        format!(", munim-computer-use {version} while this server is {VERSION}")
                    }
                    _ => String::new(),
                };
                let what = format!(
                    "this MCP server (pid {me}) reaches Chrome through the browser bridge owner ({owner}{build}), \
                     which reports: {detail}"
                );
                let stale = format!(
                    "the bridge owner has no connection from Chrome. {PROFILE_CHOOSER}. If {owner} is a stale MCP \
                     server, one from another build, or one running in a sandbox Chrome cannot reach, ending it lets a working \
                     server take over the bridge; otherwise reload the extension at chrome://extensions. \
                     {CHECK_HOST}. {DESKTOP_MEANWHILE}"
                );
                // The owner's record says when it took the bridge.
                let owner_starting = pid.and_then(|pid| {
                    bridge_diag::read_owner_record()
                        .filter(|record| u64::from(record.pid) == pid)
                        .and_then(|record| record.starting_up())
                });
                let next = match kind.as_str() {
                    "no_host" | "unknown" if browser_closed() => format!(
                        "{BROWSER_CLOSED}: {owner} has no connection from Chrome because Chrome is not open. \
                         {OPEN_CHROME}. {DESKTOP_MEANWHILE}"
                    ),
                    "no_host" if owner_starting.is_some() => format!(
                        "{owner} took the bridge {} ago, and that is expected right after a server starts or \
                         restarts: the extension reconnects to it on its own, at the latest about a minute after the \
                         bridge changed hands. Wait 30 seconds and retry; do not end {owner} or reload the extension \
                         for this. If it still fails after a minute: {stale} {TABS_AFTER_RESTART}",
                        bridge_diag::ago_secs(owner_starting.unwrap_or_default())
                    ),
                    "no_host" => match extension_problem() {
                        Some((said, step)) => format!("{said}, so {step}. Then: {stale}"),
                        None => stale,
                    },
                    // An owner too old to say which link failed.
                    "unknown" => format!("retry once. If it fails the same way, {stale}"),
                    _ => format!("{RETRY_ONCE}. If it keeps failing, {CHECK_HOST}"),
                };
                (what, next)
            }
        };
        let mut message = format!("browser_{command} could not reach Chrome: {what}.");
        if let Some(session) = args.get("session_id").and_then(Value::as_str) {
            message.push_str(&format!(
                "\nsession_id \"{session}\" is not the cause: a session only keeps its own tabs, and every session \
                 of every MCP server on this computer shares the one extension connection."
            ));
        }
        message.push_str(&format!("\nnext: {next}."));
        message
    }
}

impl Hub {
    /// Why this server is not part of the bridge, naming whoever holds it and
    /// whether the extension is even installed (#36).
    fn not_joined(&self) -> (String, String) {
        let me = std::process::id();
        let owner = bridge_diag::read_owner_record().filter(|record| record.pid != me);
        let holder = match &owner {
            Some(record) => format!("it is held by {}, {}", record.describe(), record.extension_state()),
            None => {
                let servers = bridge_diag::running_servers();
                if servers.is_empty() {
                    "no other munim-computer-use process is visible to this one, so it is held by another \
                     program, or by a server running as another user, elevated, or in a sandbox"
                        .to_string()
                } else {
                    let listed: Vec<String> =
                        servers.iter().take(6).map(|server| format!("pid {} ({})", server.pid, server.exe)).collect();
                    format!(
                        "its owner left no record this server can read (servers before 0.7.3 write none); the \
                         other munim-computer-use processes running now, one of which is probably the owner: {}",
                        listed.join(", ")
                    )
                }
            }
        };
        let why = lock(&self.join_error)
            .clone()
            .unwrap_or_else(|| "this server is still starting its first attempt to join".into());
        let what = format!(
            "this MCP server (pid {me}) has not joined the browser bridge: {holder}; {why}. This server retries \
             every 2 seconds."
        );

        let mut steps: Vec<String> = Vec::new();
        let mut said = String::new();
        if let Some((problem, step)) = extension_problem() {
            said = format!("\n{problem}");
            steps.push(step);
        }
        let denied = why.contains("different security contexts");
        match &owner {
            Some(record) if denied => steps.push(denied_step(record)),
            Some(record) if record.starting_up().is_some() => steps.push(format!(
                "pid {} took the bridge {} ago, which is expected to settle on its own within a minute; retry in \
                 30 seconds before ending anything",
                record.pid,
                bridge_diag::ago_secs(record.starting_up().unwrap_or_default())
            )),
            Some(record) if !record.extension_connected => steps.push(format!(
                "end pid {} if it is a stale or sandboxed server; this server then takes the bridge over",
                record.pid
            )),
            Some(record) => steps.push(format!(
                "retry in a few seconds; if it keeps failing, end pid {} so this server can take the bridge over",
                record.pid
            )),
            None if denied && holder.contains("probably the owner") => steps.push(
                "one of the processes above runs elevated (as administrator) or sandboxed, and if it is a build \
                 before 0.14.2 it lets only processes in that same context join. Ending it, or updating the app \
                 that started it to munim-computer-use 0.14.2 or later, lets this server take the bridge over; this \
                 server retries every 2 seconds, so the next browser call after that works"
                    .into(),
            ),
            None if holder.contains("probably the owner") => steps.push(
                "if one of the processes above is a stale or older server, ending it lets this server take the \
                 bridge over; otherwise retry in a few seconds"
                    .into(),
            ),
            None => steps.push("retry in a few seconds".into()),
        }
        steps.push(CHECK_HOST.into());
        steps.push(DESKTOP_MEANWHILE.into());
        // Each step after the first starts a sentence.
        let steps: Vec<String> = steps
            .into_iter()
            .enumerate()
            .map(|(index, step)| if index == 0 { step } else { capitalised(&step) })
            .collect();
        let what = if said.is_empty() { what.trim_end_matches('.').to_string() } else { format!("{what}{said}") };
        (what, steps.join(". "))
    }
}

/// What to do when the owner's endpoint refused this server, given what the
/// owner says about itself (#84).
fn denied_step(record: &OwnerRecord) -> String {
    let pid = record.pid;
    let then = "this server retries every 2 seconds, so the next browser call after that works";
    if record.admits_any_context() {
        // 0.14.2+ opens its endpoints to every process of its user, so a
        // refusal means a real boundary: a sandbox or another account.
        let context = if record.context.is_empty() { "in another sandbox or account".into() } else { record.context.clone() };
        format!(
            "pid {pid} runs {context}, and this server is outside it. Start both MCP servers as the same \
             unsandboxed user, or end pid {pid} (it is munim-computer-use) so this server can take the bridge \
             over; {then}"
        )
    } else {
        let context = if record.context.is_empty() {
            "elevated (as administrator) or sandboxed".to_string()
        } else {
            record.context.clone()
        };
        format!(
            "pid {pid} is munim-computer-use {}, which lets only processes in its own security context join, and it \
             probably runs {context}. Ending pid {pid}, or updating the app that started it to munim-computer-use \
             0.14.2 or later, lets this server take the bridge over; {then}",
            record.version
        )
    }
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// The extension this identity talks to is missing or off, as a sentence and
/// the step that fixes it.
fn extension_problem() -> Option<(String, String)> {
    let id = crate::identity::get().extension_ids.first()?.clone();
    bridge_diag::Presence::look(&id).problem(&id)
}

#[cfg(test)]
thread_local! {
    static TEST_BROWSER_CLOSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// No Chromium browser runs here at all, so there is no extension to connect:
/// the step is to open Chrome, not to end processes or reload the extension
/// (#118). False when the process list cannot be read.
fn browser_closed() -> bool {
    #[cfg(test)]
    {
        TEST_BROWSER_CLOSED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        bridge_diag::browser_running() == Some(false)
    }
}

const BROWSER_CLOSED: &str = "no Chrome (or other Chromium browser) is running on this computer, as far as this \
     server can see, so no extension is there to connect. Nothing is broken";
const OPEN_CHROME: &str = "open Chrome, for example launch_app \"Google Chrome\". If it shows the \"Who's using \
     Chrome?\" profile chooser, choose the profile that has the extension (get_app_state on that window, then click \
     the profile): the extension connects within seconds of its profile opening, then retry. Do not end processes \
     or reload the extension for this";
const PROFILE_CHOOSER: &str = "If Chrome shows only its \"Who's using Chrome?\" profile chooser, no profile is open \
     yet, so the extension is not running: choose the profile that has the extension (get_app_state on that window, \
     then click it) and retry before anything else";
const CHECK_HOST: &str =
    "`munim-computer-use check-native-host` in the user's own terminal shows which step Chrome fails at";
const DESKTOP_MEANWHILE: &str =
    "The desktop tools still work meanwhile: get_app_state on the browser window, then click";
const HANDOVER_RETRY: &str = "retry in a few seconds (browser_list_tabs with the same session_id shows when the \
     bridge is back). Do not end processes or reload the extension for this: the tabs this server opened stay open \
     and stay its own";
/// Browser commands that only look, so one the bridge lost on the way can be
/// sent again without doing anything twice (#116).
fn safe_to_repeat(command: &str) -> bool {
    matches!(
        command,
        "list_tabs" | "snapshot" | "read" | "screenshot" | "page_errors" | "console" | "network" | "list_downloads"
    )
}
const RETRY_ONCE: &str ="retry once in a few seconds (browser_list_tabs with the same session_id shows the link is \
     back). The interrupted action may or may not have happened: check with browser_snapshot before repeating \
     anything that is not safe to repeat";

/// `12s`, `4m`, `3h`: precise enough to tell a fresh disconnect from a stale one.
fn ago(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..90 => format!("{seconds}s"),
        90..5400 => format!("{}m", seconds / 60),
        _ => format!("{}h", seconds / 3600),
    }
}

/// Poll `ready` until it holds or `limit` passes; how long that took.
fn wait_until(limit: Duration, ready: impl Fn() -> bool) -> Duration {
    let start = Instant::now();
    while !ready() && start.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(200));
    }
    start.elapsed()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Room for a whole ordinary message: a 250-element snapshot is about 25 KB.
const MESSAGE_BUFFER: usize = 64 * 1024;

/// Write one message as a line: compact JSON and a newline. Pipes and sockets are
/// unbuffered and serde_json writes each quote, comma and escape on its own, so
/// written straight to one, a 250-element snapshot took 11,000 system calls and
/// woke its reader for most of them: 60 ms of a peer's call. Long strings (a
/// screenshot's base64) go straight through the buffer without a copy.
pub(crate) fn write_message(writer: &mut impl Write, message: &Value) -> std::io::Result<()> {
    let mut buffered = std::io::BufWriter::with_capacity(MESSAGE_BUFFER, writer);
    let written = writeln!(buffered, "{message}").and_then(|()| buffered.flush());
    // After an error, drop what is left: BufWriter would try to send it again.
    let _ = buffered.into_parts();
    written
}

/// Hand a reply line to the call waiting on its id. `from_owner` marks replies
/// from the bridge owner, whose link errors are told apart from the extension's.
fn route(pending: &Mutex<HashMap<u64, Waiter>>, line: &str, from_owner: bool) {
    let Ok(reply) = serde_json::from_str::<Value>(line) else { return };
    let Some(id) = reply.get("id").and_then(Value::as_u64) else { return };
    let Some(waiter) = lock(pending).remove(&id) else { return };
    let outcome = if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(reply.get("result").cloned().unwrap_or(json!({})))
    } else {
        let message = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the extension reported an error")
            .to_string();
        match reply.get("link").filter(|_| from_owner) {
            Some(link) => Err(CallError::Link(Link::Owner {
                kind: link.get("kind").and_then(Value::as_str).unwrap_or("unknown").to_string(),
                pid: link.get("pid").and_then(Value::as_u64),
                version: link.get("version").and_then(Value::as_str).map(str::to_string),
                detail: message,
            })),
            // What owners before 0.7.2 said for every lost or missing host.
            None if from_owner && message == "the extension disconnected" => Err(CallError::Link(Link::Owner {
                kind: "unknown".into(),
                pid: None,
                version: None,
                detail: message,
            })),
            None => Err(CallError::Extension(message)),
        }
    };
    let _ = waiter.send(outcome);
}

/// Clear a dropped connection's writer, then fail everything still waiting on it.
fn drop_connection(writer: &Mutex<Option<SendHalf>>, pending: &Mutex<HashMap<u64, Waiter>>, link: &Link) {
    *lock(writer) = None;
    let stranded: Vec<Waiter> = lock(pending).drain().map(|(_, waiter)| waiter).collect();
    for waiter in stranded {
        let _ = waiter.send(Err(CallError::Link(link.clone())));
    }
}

pub struct BrowserBridge {
    hub: Arc<Hub>,
    /// Stable id for this MCP process — the Chrome extension keys tab ownership
    /// by client so one process's exit cleanup cannot close another's tabs.
    client_id: String,
}

impl BrowserBridge {
    pub fn new() -> Self {
        let hub = Hub::new();
        let background = Arc::clone(&hub);
        std::thread::spawn(move || run_bridge(&background));
        Self { hub, client_id: new_browser_client_id() }
    }

    /// No listener — used when browser control is disabled so this process does
    /// not claim the single per-user bridge socket/pipe.
    pub fn inert() -> Self {
        Self { hub: Hub::new(), client_id: new_browser_client_id() }
    }

    pub fn is_connected(&self) -> bool {
        self.hub.connected()
    }

    /// Dispatch a `browser_*` call. `command` has the `browser_` prefix stripped.
    pub fn call(&mut self, command: &str, args: &Value) -> Result<String, String> {
        let command = if command == "press_key" { "press" } else { command };
        let result = self.call_value(command, args)?;
        Ok(describe(command, &result, args))
    }

    /// browser_screenshot: the tab as Chrome renders it, without selecting it,
    /// raising its window or capturing the screen. The image's bytes, its MIME
    /// type, and the caption (how an image pixel becomes a browser_click point).
    pub fn screenshot(&mut self, args: &Value) -> Result<(Vec<u8>, String, String), String> {
        let result = self.call_value("screenshot", args)?;
        let tab = args.get("tab_id").and_then(Value::as_i64).unwrap_or(-1);
        let bytes = result
            .get("data")
            .and_then(Value::as_str)
            .filter(|data| !data.is_empty())
            .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
            .ok_or_else(|| format!("Chrome returned no image for tab {tab}"))?;
        let mime = result.get("mimeType").and_then(Value::as_str).unwrap_or("image/png").to_string();
        Ok((bytes, mime, describe_browser_screenshot(tab, &result)))
    }

    /// Send a `browser_*` call to the extension and return its raw reply.
    fn call_value(&mut self, command: &str, args: &Value) -> Result<Value, String> {
        if let Some(session) = args.get("session_id") {
            if !session.as_str().is_some_and(|id| !id.trim().is_empty() && id.encode_utf16().count() <= 128) {
                return Err("session_id must be a nonblank string of at most 128 characters".into());
            }
        }
        check_arguments(command, args)?;
        // Local paths are checked here, on the machine running Chrome, before
        // anything reaches the extension.
        if command == "upload_file" {
            check_upload_paths(args)?;
        }
        // browser_evaluate runs code with the page's own access, so it is off
        // until the user turns it on in policy.json; no argument can.
        if command == "evaluate" {
            let policy = crate::policy::current();
            if let Some(error) = policy.error() {
                return Err(format!("{error} — fix it before using the browser"));
            }
            if !policy.evaluate_allowed() {
                return Err(crate::policy::evaluate_off_message());
            }
        }
        if !self.is_connected() {
            self.hub.await_startup();
        }
        if !self.is_connected() {
            return Err(self.hub.explain(command, args, CallError::Link(Link::NoHost)));
        }

        let mut params = self.params_for(command, args)?;
        // The extension enforces the user's site rules, because only it knows
        // which page a tab is on at the moment of the action.
        let policy = crate::policy::current();
        if let Some(error) = policy.error() {
            return Err(format!("{error} — fix it before using the browser"));
        }
        if policy.has_site_rules()
            && let Some(map) = params.as_object_mut()
        {
            map.insert("sites".into(), policy.sites_json());
        }
        if command == "evaluate"
            && policy.evaluate_allowed()
            && let Some(map) = params.as_object_mut()
        {
            map.insert("evaluateAllowed".into(), json!(true));
        }
        // Raising the tab's window takes the screen from the user: the one
        // browser call the user's "foreground" rule covers (#55).
        if command == "select_tab" && args.get("bring_to_front").and_then(Value::as_bool) == Some(true) {
            crate::policy::check_foreground("raise the tab's Chrome window over what the user is doing")
                .map_err(|error| error.to_string())?;
        }
        let timeout = call_timeout(command, args, policy.sites_ask());
        self.dispatch_with_timeout(command, params, timeout)
            .map_err(|error| self.hub.explain(command, args, error))
    }

    /// Build extension params, resolving 1-based `index` to an owned `tabId`
    /// for select_tab / close_tab when `tab_id` was omitted.
    fn params_for(&mut self, command: &str, args: &Value) -> Result<Value, String> {
        let mut params = normalise(command, args);
        if command == "request_credentials" {
            let fields = credential_fields(args, &crate::identity::get().secret_file_dirs)?;
            if let Some(map) = params.as_object_mut() {
                map.insert("fields".into(), fields);
            }
        }
        if matches!(command, "select_tab" | "close_tab") {
            let needs_tab = params
                .get("tabId")
                .and_then(Value::as_i64)
                .is_none();
            if needs_tab {
                if let Some(index) = args.get("index").and_then(Value::as_i64) {
                    let tab_id = self.tab_id_for_index(index, args)?;
                    if let Some(map) = params.as_object_mut() {
                        map.insert("tabId".into(), json!(tab_id));
                        map.remove("index");
                    }
                }
            }
        }
        Ok(params)
    }

    fn tab_id_for_index(&mut self, index: i64, args: &Value) -> Result<i64, String> {
        if index < 1 {
            return Err("index must be a 1-based tab position from browser_list_tabs".into());
        }
        let listed = self
            .dispatch("list_tabs", normalise("list_tabs", &json!({"session_id": args.get("session_id")})))
            .map_err(|error| self.hub.explain("list_tabs", args, error))?;
        let tabs = listed
            .get("tabs")
            .and_then(Value::as_array)
            .ok_or_else(|| "the extension returned no tab list".to_string())?;
        let idx = (index - 1) as usize;
        tabs.get(idx)
            .and_then(|tab| tab.get("tabId").and_then(Value::as_i64))
            .ok_or_else(|| {
                format!(
                    "no agent tab at index {index} — call browser_list_tabs ({} open)",
                    tabs.len()
                )
            })
    }

    fn dispatch(&mut self, command: &str, params: Value) -> Result<Value, CallError> {
        self.dispatch_with_timeout(command, params, CALL_TIMEOUT)
    }

    fn dispatch_with_timeout(&mut self, command: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let mut params = params;
        if let Some(map) = params.as_object_mut() {
            map.entry("clientId".to_string())
                .or_insert_with(|| json!(self.client_id.clone()));
        }
        self.hub.call(command, params, timeout)
    }
}

/// Remove the bridge socket file unless something may still answer behind it.
#[cfg(unix)]
fn unlink_stale_bridge_socket(path: &std::path::Path) {
    use std::io::ErrorKind;
    let dead = std::os::unix::net::UnixStream::connect(path)
        .is_err_and(|error| matches!(error.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused));
    if dead {
        let _ = std::fs::remove_file(path);
    }
}

/// The socket file to remove when the owner lets go, and for the bridge
/// socket the election lock, released only after the file is gone.
#[cfg(unix)]
struct BridgeSocketCleanup(std::path::PathBuf, #[allow(dead_code)] Option<std::fs::File>);

/// The owner election lock beside the bridge socket, as the macOS server
/// takes it: whoever holds it owns the bridge, and the OS releases it when
/// that process dies. Without it every survivor of an exited owner probed the
/// socket by connecting to it, and the new owner took each probe for Chrome's
/// native host: it counted a host connection, which ended its wait for the
/// real one, and failed the calls waiting on it (#116).
#[cfg(unix)]
fn take_bridge_lock(path: &std::path::Path) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&name)
        .ok()?;
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(file)
}

/// Named pipes vanish with their process; nothing to clean up.
#[cfg(windows)]
struct BridgeSocketCleanup;

#[cfg(unix)]
impl Drop for BridgeSocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn endpoint_name(path: &std::path::Path) -> std::io::Result<interprocess::local_socket::Name<'_>> {
    path.as_os_str().to_fs_name::<GenericFilePath>()
}

/// Bind the bridge the native host connects to. Failing means another live
/// server owns it (a stale Unix socket file is cleared and retried once).
fn bind_bridge() -> Option<(interprocess::local_socket::Listener, Option<BridgeSocketCleanup>)> {
    #[cfg(unix)]
    {
        let path = bridge_socket_path()?;
        // A live owner holds the lock: nothing to probe, and nothing bound.
        let lock = take_bridge_lock(&path)?;
        // Create-first: never unlink based on a probe that can race another
        // server binding between the connect in `unlink_stale_bridge_socket`
        // and its `remove_file`.
        // With the lock held, only an owner from before 0.17.1, which takes
        // no lock, can still be behind a socket file that answers.
        let listener = ListenerOptions::new().name(endpoint_name(&path).ok()?).create_sync().ok().or_else(|| {
            unlink_stale_bridge_socket(&path);
            ListenerOptions::new().name(endpoint_name(&path).ok()?).create_sync().ok()
        })?;
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            eprintln!("munim-computer-use: bridge socket chmod failed: {error}");
            return None;
        }
        Some((listener, Some(BridgeSocketCleanup(path, Some(lock)))))
    }
    #[cfg(windows)]
    {
        let name = bridge_pipe_name().to_ns_name::<GenericNamespaced>().ok()?;
        with_pipe_security(ListenerOptions::new().name(name)).create_sync().ok().map(|listener| (listener, None))
    }
}

/// The access list both bridge pipes are created with: SYSTEM and this user,
/// whatever the token (#84). The default list names the creator's token owner,
/// which for an elevated server is the Administrators group, so an ordinary
/// MCP server or Chrome's native host of the same user got "Access is denied"
/// and the browser was unreachable until the elevated server exited. Other
/// users and the network stay out (the pipe also rejects remote clients).
#[cfg(windows)]
fn pipe_security_sddl() -> Option<String> {
    static SDDL: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SDDL.get_or_init(|| {
        let sid = crate::platform::session::user_sid_string();
        if sid.is_none() {
            eprintln!("munim-computer-use: could not read this user's SID; the bridge keeps the default pipe access");
        }
        sid.map(|sid| format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})"))
    })
    .clone()
}

#[cfg(windows)]
fn with_pipe_security(options: ListenerOptions<'_>) -> ListenerOptions<'_> {
    use interprocess::os::windows::local_socket::ListenerOptionsExt;
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;
    let descriptor = pipe_security_sddl()
        .and_then(|sddl| widestring::U16CString::from_str(sddl).ok())
        .and_then(|sddl| SecurityDescriptor::deserialize(&sddl).ok());
    match descriptor {
        Some(descriptor) => options.security_descriptor(descriptor),
        None => options,
    }
}

/// The owner's endpoint for peer MCP processes: the bridge name plus `.rpc`.
#[cfg(unix)]
fn rpc_socket_path() -> Option<PathBuf> {
    let path = bridge_socket_path()?;
    let mut name = path.file_name()?.to_os_string();
    name.push(".rpc");
    Some(path.with_file_name(name))
}

fn bind_rpc() -> Option<(interprocess::local_socket::Listener, Option<BridgeSocketCleanup>)> {
    #[cfg(unix)]
    {
        let path = rpc_socket_path()?;
        // Only the bridge owner reaches this, so any file here is a dead owner's.
        let _ = std::fs::remove_file(&path);
        let listener = ListenerOptions::new().name(endpoint_name(&path).ok()?).create_sync().ok()?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).ok()?;
        Some((listener, Some(BridgeSocketCleanup(path, None))))
    }
    #[cfg(windows)]
    {
        let name = format!("{}.rpc", bridge_pipe_name()).to_ns_name::<GenericNamespaced>().ok()?;
        with_pipe_security(ListenerOptions::new().name(name)).create_sync().ok().map(|listener| (listener, None))
    }
}

/// The owner's peer endpoint, or why it could not be reached.
pub(crate) fn connect_rpc() -> std::io::Result<Stream> {
    #[cfg(unix)]
    {
        let path = rpc_socket_path().ok_or_else(|| {
            std::io::Error::other("there is no private directory for the bridge socket (see the server's log)")
        })?;
        Stream::connect(endpoint_name(&path)?)
    }
    #[cfg(windows)]
    {
        let name = format!("{}.rpc", bridge_pipe_name()).to_ns_name::<GenericNamespaced>()?;
        Stream::connect(name)
    }
}

/// Owner election, repeated for the life of the process. The first server to
/// bind the bridge owns the extension and serves later servers over RPC, so
/// every MCP process gets the browser, each with its own tabs. When the owner
/// exits its peers lose the RPC link and run the election again.
fn run_bridge(hub: &Arc<Hub>) {
    lock(&hub.started).get_or_insert_with(Instant::now);
    loop {
        if let Some((listener, _cleanup)) = bind_bridge() {
            *lock(&hub.owned_since) = Some(Instant::now());
            *lock(&hub.join_error) = None;
            hub.record_owner();
            let peers = Arc::clone(hub);
            std::thread::spawn(move || serve_peers_for_life(&peers));
            serve_extension(hub, &listener);
            return;
        }
        let joined = connect_rpc();
        if let Err(error) = &joined {
            *lock(&hub.join_error) = Some(bridge_diag::join_failure(error));
        }
        if let Ok(stream) = joined {
            *lock(&hub.join_error) = None;
            let owner = bridge_diag::read_owner_record().map(|record| record.pid).filter(|&pid| pid != std::process::id());
            follow_owner(hub, stream, owner);
            // The owner went away. Every survivor runs the election again at
            // once; the OS lets exactly one bind, and the rest join it.
            continue;
        }
        // An owner is starting up, or one without the peer endpoint (an older
        // build) holds the bridge; accessibility tools still work meanwhile.
        // Right after an owner left, look again soon: the next owner opens its
        // peer endpoint a moment after it binds, and calls are waiting (#116).
        std::thread::sleep(if hub.handing_over().is_some() { HANDOVER_POLL } else { Duration::from_secs(2) });
    }
}

/// How often a peer whose owner just left runs the election again.
const HANDOVER_POLL: Duration = Duration::from_millis(250);

/// Peer: route the owner's replies until it closes the link, then mark the
/// handover so calls made meanwhile wait for the next owner (#116).
fn follow_owner(hub: &Hub, stream: Stream, owner: Option<u32>) {
    let (recv, send) = stream.split();
    *lock(&hub.owner_pid) = owner;
    *lock(&hub.rpc) = Some(send);
    hub.link_up();
    for line in BufReader::new(recv).lines() {
        let Ok(line) = line else { break };
        route(&hub.rpc_pending, &line, true);
    }
    // Marked before the waiting calls are woken, so they see the handover.
    *lock(&hub.owner_left) = Some((Instant::now(), owner));
    *lock(&hub.owner_pid) = None;
    drop_connection(&hub.rpc, &hub.rpc_pending, &Link::OwnerGone);
}

fn accept_loop(listener: &interprocess::local_socket::Listener, mut on_stream: impl FnMut(Stream)) {
    let mut accept_failures: u32 = 0;
    loop {
        match listener.accept() {
            Ok(stream) => {
                accept_failures = 0;
                on_stream(stream);
            }
            Err(_) => {
                accept_failures = accept_failures.saturating_add(1);
                if accept_failures >= 8 {
                    // Persistent accept errors (listener torn down) — exit
                    // instead of spinning a CPU core.
                    return;
                }
                std::thread::sleep(Duration::from_millis(50 * u64::from(accept_failures)));
            }
        }
    }
}

/// Keep the peer endpoint open for as long as this process owns the bridge: a
/// closed one would lock every later MCP server out of the browser for good.
fn serve_peers_for_life(hub: &Arc<Hub>) {
    let mut reported = false;
    loop {
        match bind_rpc() {
            Some((listener, _cleanup)) => {
                hub.peer_endpoint.store(true, Ordering::Relaxed);
                hub.record_owner();
                reported = false;
                serve_peers(hub, &listener);
            }
            None if !reported => {
                eprintln!("munim-computer-use: could not open the bridge for other MCP servers; retrying");
                reported = true;
            }
            None => {}
        }
        hub.peer_endpoint.store(false, Ordering::Relaxed);
        hub.record_owner();
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Accept the native host and route its replies to the waiting calls.
fn serve_extension(hub: &Arc<Hub>, listener: &interprocess::local_socket::Listener) {
    accept_loop(listener, |stream| {
        let (recv, send) = stream.split();
        *lock(&hub.extension) = Some(send);
        hub.link_up();
        {
            let mut host = lock(&hub.host);
            host.connections += 1;
            host.changed_at = Some(Instant::now());
        }
        hub.record_owner();
        for line in BufReader::new(recv).lines() {
            let Ok(line) = line else { break };
            route(&hub.pending, &line, false);
        }
        // The host went away; clear the writer so `call` reports honestly, and
        // wake any in-flight call instead of letting it sit until CALL_TIMEOUT.
        drop_connection(&hub.extension, &hub.pending, &Link::HostDropped);
        lock(&hub.host).changed_at = Some(Instant::now());
        hub.record_owner();
    });
}

/// Serve each peer MCP process on its own thread: a peer stays connected for
/// its whole life, so serving it inline would strand every later peer.
fn serve_peers(hub: &Arc<Hub>, listener: &interprocess::local_socket::Listener) {
    accept_loop(listener, |stream| {
        let hub = Arc::clone(hub);
        std::thread::spawn(move || serve_peer(&hub, stream));
    });
}

fn serve_peer(hub: &Hub, stream: Stream) {
    let (recv, mut send) = stream.split();
    // Client ids seen on this peer, closed when it disconnects so only that
    // MCP process's tabs go.
    let mut client_ids: HashSet<String> = HashSet::new();
    for line in BufReader::new(recv).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            // Answered here, never forwarded: check-native-host asks it to say
            // who owns the bridge and whether the extension is connected.
            Ok(request) if request.get("command").and_then(Value::as_str) == Some("bridge_status") => json!({
                "id": request.get("id").cloned().unwrap_or(json!(-1)),
                "ok": true,
                "result": hub.owner_record().to_json(),
            }),
            Ok(request) if request.get("command").and_then(Value::as_str).is_some() => {
                let id = request.get("id").cloned().unwrap_or(json!(-1));
                let command = request.get("command").and_then(Value::as_str).unwrap_or_default();
                let mut params = request.get("params").cloned().filter(Value::is_object).unwrap_or(json!({}));
                let client_id = match params.get("clientId").and_then(Value::as_str) {
                    Some(client_id) if !client_id.is_empty() => client_id.to_string(),
                    // A peer that sends no clientId still gets one stable id.
                    _ => client_ids
                        .iter()
                        .find(|known| known.starts_with("rpc-"))
                        .cloned()
                        .unwrap_or_else(|| format!("rpc-{}", new_browser_client_id())),
                };
                params["clientId"] = json!(client_id);
                client_ids.insert(client_id);
                // A peer says how long its call may take: a credential prompt
                // waits minutes for the user, not the 20 s of a click (#103).
                match hub.direct_call(command, params, peer_timeout(&request)) {
                    Ok(result) => json!({ "id": id, "ok": true, "result": result }),
                    // Say which link failed and who we are, so the peer can tell
                    // the user which server to look at (#28).
                    Err(CallError::Link(link)) => json!({
                        "id": id,
                        "ok": false,
                        "error": hub.owner_detail(&link),
                        "link": { "kind": link.kind(), "pid": std::process::id(), "version": VERSION },
                    }),
                    Err(CallError::Extension(error) | CallError::Timeout(error)) => {
                        json!({ "id": id, "ok": false, "error": error })
                    }
                }
            }
            _ => json!({ "id": -1, "ok": false, "error": "invalid RPC request" }),
        };
        if write_message(&mut send, &response).is_err() {
            break;
        }
    }
    for client_id in client_ids {
        let _ = hub.direct_call("close_client_tabs", json!({ "clientId": client_id }), Duration::from_secs(2));
    }
}

/// How long an owner waits for the extension on a peer's behalf: what the peer
/// asked for, within bounds. Older peers send nothing and get the plain
/// command time.
fn peer_timeout(request: &Value) -> Duration {
    request
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .map_or(CALL_TIMEOUT, |ms| Duration::from_millis(ms).clamp(CALL_TIMEOUT, MAX_PEER_TIMEOUT))
}

/// The longest any browser call waits: a credential prompt at its cap, plus
/// the headroom `call_timeout` adds, with room to spare.
const MAX_PEER_TIMEOUT: Duration = Duration::from_secs(CREDENTIAL_MAX_WAIT_SECS + 120);

/// A call the extension took but did not answer in time. The link to Chrome was
/// up when it was sent, so this is not a disconnect; say so, say what it means
/// for a prompt, and say what to do (#103).
fn timeout_message(command: &str, waited: Duration) -> String {
    let mut message = format!(
        "browser_{command} got no reply from Chrome's extension within {} s. The link to Chrome was up when the \
         call was sent, so the extension, or the page it was working on, did not answer in time",
        waited.as_secs()
    );
    if command == "request_credentials" {
        message.push_str(
            ". This is not the user's answer: a user who does not answer within timeout_seconds gets a reply \
             that says so. The prompt may have been shown and may still be open in Chrome, and if the user fills \
             it the fields are still filled, so check the page with browser_snapshot before asking again",
        );
    }
    message.push_str(
        ".\nnext: calls with the same session_id run in order in the extension and wait behind this one, so use \
         another session_id for other work meanwhile. Retry once; browser_list_tabs shows whether the extension \
         answers at all. If browser calls keep timing out, reload the extension at chrome://extensions or \
         restart Chrome.",
    );
    message
}

/// Default wait for a user answering browser_request_credentials, and the cap.
const CREDENTIAL_WAIT_SECS: u64 = 180;
const CREDENTIAL_MAX_WAIT_SECS: u64 = 600;
/// Headroom over the extension's own waits, so it answers before we give up.
const PROMPT_GRACE: Duration = Duration::from_secs(15);

/// How long to wait for the extension. Anything that can put a prompt in front
/// of the user, or wait for a page to load, needs longer than a plain command.
fn call_timeout(command: &str, args: &Value, sites_ask: bool) -> Duration {
    let mut timeout = CALL_TIMEOUT;
    if command == "request_credentials" {
        let wait = args
            .get("timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(CREDENTIAL_WAIT_SECS)
            .clamp(10, CREDENTIAL_MAX_WAIT_SECS);
        timeout = Duration::from_secs(wait) + PROMPT_GRACE;
    }
    if sites_ask {
        // The extension's site approval prompt waits up to two minutes.
        timeout = timeout.max(Duration::from_secs(120) + PROMPT_GRACE);
    }
    if args.get("return_state").and_then(Value::as_bool) == Some(true)
        || READINESS_CONDITIONS.iter().any(|key| args.get(*key).is_some_and(|value| !value.is_null()))
    {
        timeout += Duration::from_secs(15);
    }
    if command == "download" {
        // The download itself may take up to its own timeout (at most 5 minutes).
        let budget = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(60_000).clamp(1000, 300_000);
        timeout = timeout.max(Duration::from_millis(budget) + Duration::from_secs(15));
    }
    if command == "evaluate" {
        // The expression's own budget (at most 10 s) runs inside the call.
        let budget = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(5000).min(10_000);
        timeout += Duration::from_millis(budget);
    }
    timeout
}

/// The readiness conditions an action (with return_state) or browser_snapshot
/// may wait for; at most one per call.
const READINESS_CONDITIONS: [&str; 3] = ["wait_for_selector", "wait_for_text", "wait_for_text_gone"];

/// Commands whose readiness wait only runs with return_state=true.
fn is_action(command: &str) -> bool {
    matches!(
        command,
        "click" | "hover" | "type" | "fill" | "select_option" | "upload_file" | "press" | "navigate" | "scroll" | "drag"
    )
}

/// Arguments the extension would refuse anyway, checked here so the reply is
/// immediate and worded the same on every platform: one readiness condition
/// at most, text waits of 1–500 characters, a condition on an action only with
/// return_state, and browser_navigate's url only with action url.
fn check_arguments(command: &str, args: &Value) -> Result<(), String> {
    let given: Vec<&str> =
        READINESS_CONDITIONS.iter().copied().filter(|key| args.get(*key).is_some_and(|value| !value.is_null())).collect();
    if given.len() > 1 {
        return Err(format!("pass at most one of wait_for_selector, wait_for_text and wait_for_text_gone (got {})", given.join(" and ")));
    }
    for key in ["wait_for_text", "wait_for_text_gone"] {
        if let Some(value) = args.get(key).filter(|value| !value.is_null()) {
            let ok = value.as_str().is_some_and(|text| {
                let count = text.chars().count();
                !text.trim().is_empty() && count <= 500
            });
            if !ok {
                return Err(format!("{key} must be nonempty text of at most 500 characters"));
            }
        }
    }
    if let Some(key) = given.first()
        && is_action(command)
        && args.get("return_state").and_then(Value::as_bool) != Some(true)
    {
        return Err(format!("{key} requires return_state=true on actions"));
    }
    if command == "navigate" {
        let url = args.get("url").filter(|value| !value.is_null());
        match args.get("action").and_then(Value::as_str).unwrap_or("url") {
            "url" if url.is_none() => return Err("missing required argument 'url' (or pass action back, forward or reload)".into()),
            "url" => {}
            "back" | "forward" | "reload" if url.is_some() => {
                return Err("url is only for action url — leave it out for back, forward and reload".into());
            }
            "back" | "forward" | "reload" => {}
            other => return Err(format!("action must be url, back, forward or reload (got {other})")),
        }
    }
    Ok(())
}

/// Translate tool arguments into the extension's parameter names.
fn normalise(_command: &str, args: &Value) -> Value {
    let mut params = json!({});
    let map = params.as_object_mut().expect("just built an object");
    if let Some(tab) = args.get("tab_id").and_then(Value::as_i64) {
        map.insert("tabId".into(), json!(tab));
    }
    if let Some(session) = args.get("session_id").filter(|v| !v.is_null()) {
        map.insert("sessionId".into(), session.clone());
    }
    for key in [
        "url", "text", "key", "modifiers", "index", "x", "y", "all", "query", "offset", "limit", "fields", "reason", "paths",
        "action", "format", "quality", "values", "button", "direction", "amount", "to", "steps", "levels", "pattern",
        "filter", "types", "expression", "filename",
    ] {
        if let Some(value) = args.get(key) {
            map.insert(key.into(), value.clone());
        }
    }
    for (from, to) in [
        ("max_chars", "maxChars"),
        ("include_links", "includeLinks"),
        ("return_state", "returnState"),
        ("wait_for_selector", "waitForSelector"),
        ("wait_timeout_ms", "waitTimeoutMs"),
        ("bring_to_front", "bringToFront"),
        ("prompt_text", "promptText"),
        ("dialog_id", "dialogId"),
        ("max_width", "maxWidth"),
        ("wait_for_text", "waitForText"),
        ("wait_for_text_gone", "waitForTextGone"),
        ("click_count", "clickCount"),
        ("full_page", "fullPage"),
        ("from_index", "fromIndex"),
        ("from_x", "fromX"),
        ("from_y", "fromY"),
        ("to_index", "toIndex"),
        ("to_x", "toX"),
        ("to_y", "toY"),
        ("failed_only", "failedOnly"),
        ("request_id", "requestId"),
        ("include_body", "includeBody"),
        ("timeout_ms", "timeoutMs"),
    ] {
        if let Some(value) = args.get(from) {
            map.insert(to.into(), value.clone());
        }
    }
    if let Some(seconds) = args.get("timeout_seconds").and_then(Value::as_u64) {
        map.insert("timeoutMs".into(), json!(seconds.clamp(10, CREDENTIAL_MAX_WAIT_SECS) * 1000));
    }
    // Keep `index` in the wire params for commands that still accept it; select_tab
    // / close_tab resolve index → tabId in `BrowserBridge::params_for` before dispatch.
    params
}

/// What browser_select_tab actually did (#43). The extension only shows an
/// agent tab on its own when the user is already looking at one of the
/// agent's tabs, so "switched" would often be false: say whether the tab is
/// now the window's visible tab, and how to show it when it is not.
fn describe_select(tab: i64, result: &Value) -> String {
    match result.get("activated").and_then(Value::as_bool) {
        Some(true) if result.get("windowFocused").and_then(Value::as_bool) == Some(true) => {
            format!("tab {tab} is reported active by Chrome and its window was brought to front; page rendering is not verified")
        }
        Some(true) => format!("tab {tab} is reported active by Chrome; page rendering is not verified"),
        Some(false) => format!(
            "tab {tab} was NOT brought to front: the user is on one of their own tabs in that window, \
             so it stays in the background (browser_list_tabs still shows their tab as active). \
             browser_snapshot, browser_read, browser_screenshot, browser_click, browser_type, browser_fill and browser_press_key \
             work on it as it is, so leave the user on their tab; bring_to_front=true interrupts them and is only for native \
             keyboard input that cannot work any other way"
        ),
        // An extension older than 0.9.3 does not report the outcome.
        None => format!(
            "asked Chrome to select tab {tab}; this browser extension is too old to report whether it became \
             visible — check browser_list_tabs, or update the extension"
        ),
    }
}

/// Render a reply as the tool text the macOS server produces.
fn describe(command: &str, result: &Value, args: &Value) -> String {
    match command {
        // A freshly opened tab has not loaded yet, so the reply usually carries
        // no title and no url. Echo the requested address instead of rendering
        // an empty pair the model would read as a failed open.
        "open_tab" => {
            let tab = result.get("tabId").and_then(Value::as_i64).unwrap_or(-1);
            let title = result.get("title").and_then(Value::as_str).unwrap_or("");
            let url = result
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty() && *url != "about:blank")
                .or_else(|| args.get("url").and_then(Value::as_str))
                .unwrap_or("about:blank");
            let mut line = if title.is_empty() {
                format!("opened {url} in the agent tab group (tab_id={tab})")
            } else {
                format!("opened tab_id={tab} — {title}  [{url}]")
            };
            // The tab opened but is not in the group (#59): say both.
            if let Some(note) = result.get("note").and_then(Value::as_str) {
                line = format!("opened {url} as tab_id={tab} — {note}");
            }
            line
        }
        "list_tabs" => describe_tabs(result),
        "use_tab" => {
            let tab = result
                .get("tabId")
                .and_then(Value::as_i64)
                .or_else(|| args.get("tab_id").and_then(Value::as_i64))
                .unwrap_or(-1);
            // #106: held under this session_id by another server process.
            if result.get("takenBack").and_then(Value::as_bool) == Some(true) {
                let from = result.get("from").and_then(Value::as_str).unwrap_or("another MCP server process");
                let then = if result.get("adopted").and_then(Value::as_bool) == Some(true) {
                    "It is still the user's tab: call browser_release_tab when done, and never browser_close_tab it."
                } else {
                    "It is this server's own tab again, in its tab group."
                };
                return format!(
                    "took tab {tab} back from {from}, an earlier server with this session_id — {}  [{}]. {then}",
                    result.get("title").and_then(Value::as_str).unwrap_or(""),
                    result.get("url").and_then(Value::as_str).unwrap_or("")
                );
            }
            if result.get("adopted").and_then(Value::as_bool) != Some(true) {
                return format!("tab {tab} was already the agent's — nothing to take over");
            }
            format!(
                "now driving the user's tab {tab} — {}  [{}]. It stayed where it was; \
                 call browser_release_tab when done, and never browser_close_tab it.",
                result.get("title").and_then(Value::as_str).unwrap_or(""),
                result.get("url").and_then(Value::as_str).unwrap_or("")
            )
        }
        "release_tab" => {
            let tab = result
                .get("released")
                .and_then(Value::as_i64)
                .or_else(|| args.get("tab_id").and_then(Value::as_i64))
                .unwrap_or(-1);
            if result.get("handedOff").and_then(Value::as_bool) == Some(true) {
                format!(
                    "handed tab {tab} to the user: it left the agent's tab group and stays open as their tab, so no \
                     cleanup closes it, including the one when this MCP server exits. browser_use_tab takes it over \
                     again if needed"
                )
            } else {
                format!("released tab {tab} back to the user")
            }
        }
        "snapshot" => format!("{}{}", describe_readiness(result), describe_snapshot(result)),
        // The extension words these itself, so both servers print the same.
        "console" | "network" | "evaluate" | "download" | "list_downloads" => extension_text(command, result),
        "read" => describe_read(result),
        "page_errors" => describe_page_errors(result, args),
        "handle_dialog" => describe_handled_dialog(result, args),
        "request_credentials" => describe_credentials(result, args),
        "close_all_tabs" => {
            let closed = result.get("closed").and_then(Value::as_i64).unwrap_or(0);
            let released = result.get("released").and_then(Value::as_i64).unwrap_or(0);
            let mut parts: Vec<String> = Vec::new();
            if closed > 0 {
                parts.push(format!(
                    "closed {closed} agent tab{} and removed the tab group",
                    if closed == 1 { "" } else { "s" }
                ));
            }
            if released > 0 {
                parts.push(format!(
                    "released {released} of the user's tab{} back to them",
                    if released == 1 { "" } else { "s" }
                ));
            }
            if parts.is_empty() {
                "nothing to clean up — the agent had no tabs open".to_string()
            } else {
                parts.join(", ")
            }
        }
        // The remaining commands have no interesting payload, so the useful
        // confirmation is what was done and where. Worded as the macOS server
        // words it, so a model reads the same feedback on either platform.
        other => {
            let tab = match other {
                "select_tab" => result.get("tabId").and_then(Value::as_i64),
                "close_tab" => result
                    .get("closed")
                    .and_then(Value::as_i64)
                    .or_else(|| result.get("released").and_then(Value::as_i64))
                    .or_else(|| result.get("tabId").and_then(Value::as_i64)),
                _ => None,
            }
            .or_else(|| args.get("tab_id").and_then(Value::as_i64))
            .or_else(|| args.get("index").and_then(Value::as_i64))
            .unwrap_or(-1);
            let line = match other {
                "click" => format!("clicked in tab {tab}{}", describe_click_route(result)),
                "type" => format!(
                    "typed {} characters into tab {tab}{}",
                    args.get("text").and_then(Value::as_str).unwrap_or("").chars().count(),
                    note_suffix(result)
                ),
                "fill" => describe_fill(tab, result, args),
                "upload_file" => describe_upload(tab, result, args),
                "select_option" => describe_select_option(tab, result),
                "hover" => describe_hover(tab, result),
                "press" => {
                    let mut line = format!(
                        "pressed {} in tab {tab}",
                        result
                            .get("pressed")
                            .and_then(Value::as_str)
                            .or_else(|| args.get("key").and_then(Value::as_str))
                            .unwrap_or("?")
                    );
                    // Tab says where focus went, so the next type is not a guess.
                    if result.get("handledByPage").and_then(Value::as_bool) == Some(true) {
                        line.push_str(" — the page handled it itself");
                    } else if let Some(focused) = result.get("focused").and_then(Value::as_str) {
                        line.push_str(&format!(" — focus is now on {focused}"));
                        if let Some(selected) = result.get("selected").and_then(Value::as_i64).filter(|n| *n > 0) {
                            line.push_str(&format!(
                                " with {selected} character{} selected",
                                if selected == 1 { "" } else { "s" }
                            ));
                        }
                    }
                    // Backspace says when it could not check or had to edit itself, and a
                    // shortcut says when it was sent as this platform's version of it.
                    line.push_str(&note_suffix(result));
                    line
                }
                "navigate" => match result.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    Some(text) => format!("{text}{}", note_suffix(result)),
                    None => format!(
                        "navigated tab {tab} to {}{}",
                        args.get("url").and_then(Value::as_str).unwrap_or(""),
                        note_suffix(result)
                    ),
                },
                "scroll" | "drag" => extension_text(other, result),
                "select_tab" => describe_select(tab, result),
                // An adopted tab comes back as a release, so say what happened.
                "close_tab" if result.get("released").is_some() => {
                    format!("tab {tab} was the user's — released it instead of closing")
                }
                "close_tab" => format!("closed tab {tab}"),
                _ => format!("{other} ok"),
            };
            // return_state: the page as it stands after the action.
            match result.get("snapshot") {
                Some(snapshot) => format!(
                    "{line}\n\n{}page after the action (earlier indices are no longer valid):\n{}",
                    describe_readiness(result),
                    describe_snapshot(snapshot)
                ),
                None => line,
            }
        }
    }
}

/// What browser_fill left in the field: exactly the text, or what the page
/// made of it, so a mask, a length limit or a page that refused is visible.
/// Worded as the macOS server words it.
fn describe_fill(tab: i64, result: &Value, args: &Value) -> String {
    let target = result.get("target").and_then(Value::as_str).unwrap_or("the field");
    let count = args.get("text").and_then(Value::as_str).unwrap_or("").chars().count();
    let mut line = if count == 0 {
        format!("cleared {target} in tab {tab}")
    } else {
        format!("filled {target} in tab {tab} with {count} characters, replacing its value")
    };
    if result.get("matches").and_then(Value::as_bool) == Some(false) {
        let actual = result.get("actualLength").and_then(Value::as_i64).unwrap_or(0);
        line.push_str(&format!(" — but the field now holds {actual} characters that differ from the text"));
        if let Some(value) = result.get("value").and_then(Value::as_str) {
            line.push_str(&format!(": \"{value}\""));
        }
        line.push_str(" (the page changed or limited what was entered)");
    }
    line.push_str(&note_suffix(result));
    line
}

/// What browser_select_option chose, read back from the select, and whether
/// the page saw a change. Worded as the macOS server words it.
fn describe_select_option(tab: i64, result: &Value) -> String {
    let target = result.get("target").and_then(Value::as_str).unwrap_or("the select");
    let selected: Vec<String> = result
        .get("selected")
        .and_then(Value::as_array)
        .map(|labels| labels.iter().filter_map(Value::as_str).map(|label| format!("\"{label}\"")).collect())
        .unwrap_or_default();
    let chosen = if selected.is_empty() { "nothing".to_string() } else { selected.join(", ") };
    let mut line = format!("{target} in tab {tab} now has {chosen} selected");
    line.push_str(if result.get("changed").and_then(Value::as_bool) == Some(false) {
        " — it already had that, so the page got no change event"
    } else {
        " — the page got its input and change events"
    });
    line.push_str(&note_suffix(result));
    line
}

/// Where browser_hover rested the agent's pointer, and how it got there.
fn describe_hover(tab: i64, result: &Value) -> String {
    let at = match result.get("target").and_then(Value::as_str) {
        Some(target) => target.to_string(),
        None => format!(
            "({}, {})",
            result.get("x").and_then(Value::as_f64).unwrap_or(0.0).round(),
            result.get("y").and_then(Value::as_f64).unwrap_or(0.0).round()
        ),
    };
    let mut line = format!("hovered over {at} in tab {tab}");
    match result.get("route").and_then(Value::as_str) {
        Some("input") => line.push_str(" with the real mouse pointer; nothing was pressed"),
        _ => {
            let why = result.get("why").and_then(Value::as_str).unwrap_or("real input could not reach it");
            line.push_str(&format!(
                " as page events ({why}); nothing was pressed. Hover handlers ran, CSS :hover styles do not apply"
            ));
        }
    }
    line.push_str(&note_suffix(result));
    line
}

/// Most files one browser_upload_file call attaches; the extension holds the same limit.
const UPLOAD_MAX_FILES: usize = 50;

/// browser_upload_file's paths, checked before anything is sent: each must be
/// an absolute path of a regular file this process can read. The extension
/// reaches this server over native messaging, so this is the machine running
/// Chrome, where Chrome will read the files. Chrome itself attaches a missing
/// path without complaint, as a file the site then fails to read.
fn check_upload_paths(args: &Value) -> Result<(), String> {
    let Some(paths) = args.get("paths").and_then(Value::as_array) else {
        return Err("missing required argument 'paths' (absolute paths of the files to attach)".into());
    };
    if paths.is_empty() || paths.len() > UPLOAD_MAX_FILES {
        return Err(format!("paths must list 1 to {UPLOAD_MAX_FILES} absolute file paths"));
    }
    for (at, path) in paths.iter().enumerate() {
        let Some(text) = path.as_str().filter(|text| !text.trim().is_empty()) else {
            return Err(format!("paths[{at}] must be a nonempty string"));
        };
        let file = std::path::Path::new(text);
        let problem = if !file.is_absolute() {
            Some("is not an absolute path; pass the full path of the file".to_string())
        } else {
            match std::fs::metadata(file) {
                Ok(meta) if meta.is_dir() => Some("is a folder, not a file".to_string()),
                Ok(meta) if !meta.is_file() => Some("is not a regular file".to_string()),
                Ok(_) => std::fs::File::open(file).err().map(|error| format!("cannot be read: {error}")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Some("does not exist on this computer".to_string())
                }
                Err(error) => Some(format!("cannot be read: {error}")),
            }
        };
        if let Some(problem) = problem {
            return Err(format!(
                "not attached: {text} {problem}. Paths are on the computer running Chrome and this server; \
                 nothing was sent to the page"
            ));
        }
    }
    Ok(())
}

/// What browser_upload_file left in the input: the files it holds, read back
/// from the page, and whether the page saw them arrive. A page can act on its
/// change event at once: sites that upload as soon as files are picked read
/// them in the handler and then empty or replace the input, so an input that
/// holds nothing afterwards is not a failed attach, and the reply never
/// claims the site has not received them. Worded as the macOS server words it.
fn describe_upload(tab: i64, result: &Value, args: &Value) -> String {
    let names = |key: &str| -> Vec<&str> {
        result
            .get(key)
            .and_then(Value::as_array)
            .map(|files| files.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    let target = result.get("target").and_then(Value::as_str).unwrap_or("the file input");
    let held = names("files");
    let received = names("received");
    let taken = result.get("taken").and_then(Value::as_str).filter(|_| !received.is_empty());
    // What the page got: the files in its events when it took them away,
    // otherwise what the input holds.
    let files = if taken.is_some() { &received } else { &held };
    let sent = args.get("paths").and_then(Value::as_array).map_or(0, Vec::len);
    let mut line = format!(
        "attached {} file{} to {target} in tab {tab}",
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    );
    if !files.is_empty() {
        line.push_str(&format!(": {}", files.join(", ")));
    }
    if files.len() != sent {
        line.push_str(&format!(" — but {sent} were sent, so the page did not get what was asked"));
    }
    if let Some(taken) = taken {
        line.push_str(if taken == "replaced" {
            " — the page took them in its change event and then replaced the input with a new one"
        } else {
            " — the page took them in its change event and then emptied the input"
        });
        line.push_str(
            ", as sites that upload as soon as files are picked do, so the upload has most likely started. \
             No form was submitted. Do not attach them again: check the page for the upload's progress or result \
             (a thumbnail, a file name, a link in the text) first.",
        );
        return line;
    }
    if result.pointer("/events/change").and_then(Value::as_bool) == Some(true) {
        line.push_str(
            " — the page got its change event. No form was submitted. The files are in the input, but a site \
             that uploads as soon as files are picked may already be sending them, so check the page before \
             attaching again. Submit the form or press the page's upload button yourself when that is wanted, \
             then check the page.",
        );
    } else {
        line.push_str(
            " — the page got no change event, so it may not have noticed them. No form was submitted: the files \
             are only staged in the input. Submit the form or press the page's upload button yourself when that \
             is wanted, then check the page.",
        );
    }
    line
}

/// Which element an indexed click pressed and how, so a click the page ignored
/// can be told from one that went to a stale index. Coordinate clicks, and
/// extensions older than 0.9.2, report neither.
fn describe_click_route(result: &Value) -> String {
    let Some(target) = result.get("target").and_then(Value::as_str) else {
        // A coordinate click still says when it made the page open a dialog.
        return note_suffix(result);
    };
    let mut line = match result.get("route").and_then(Value::as_str) {
        Some("input") => format!(" — {target}, with real mouse input"),
        _ => {
            let why = result.get("why").and_then(Value::as_str).unwrap_or("real input could not reach it");
            format!(" — {target}, as page events ({why})")
        }
    };
    // A checkbox, radio or switch says what it is now, and whether that changed.
    if let Some(state) = result.get("state").and_then(Value::as_str).filter(|state| !state.is_empty()) {
        line.push_str(&format!(" — it is now {state}"));
    }
    line.push_str(&note_suffix(result));
    line
}

/// Readiness is separate from action success; never imply a retry is safe.
fn describe_readiness(result: &Value) -> String {
    let Some(readiness) = result.get("readiness") else {
        // A current extension always reports readiness with an action's
        // snapshot, and a total with a snapshot. Without them the extension is
        // older than this server and silently ignored the new arguments; say so
        // rather than let the agent believe it waited or paged.
        let stale = result.get("snapshot").is_some()
            || (result.get("elements").is_some() && result.get("total").is_none());
        return if stale { "note: the Chrome extension is older than this server, so wait_for_selector, wait_for_text, offset and limit were ignored — update it and reload it at chrome://extensions.\n".to_string() } else { String::new() };
    };
    let status = readiness.get("status").and_then(Value::as_str).unwrap_or("unknown");
    let condition = readiness.get("condition").and_then(Value::as_str).unwrap_or("unknown");
    let elapsed = readiness.get("elapsedMs").and_then(Value::as_u64).unwrap_or(0);
    let mut line = format!("readiness: {status} ({condition}, {elapsed} ms)");
    if let Some(selector) = readiness.get("selector").and_then(Value::as_str) {
        line.push_str(&format!(" selector={selector}"));
    }
    if let Some(text) = readiness.get("text").and_then(Value::as_str) {
        line.push_str(&format!(" text=\"{text}\""));
    }
    if let Some(frame) = readiness.get("frame").and_then(Value::as_str) {
        line.push_str(&format!(" in frame \"{frame}\""));
    }
    if let Some(error) = readiness.get("error").and_then(Value::as_str) {
        line.push_str(&format!(" — {error}"));
    }
    if let Some(frames) = readiness.get("frames").and_then(Value::as_u64).filter(|&n| n > 0) {
        line.push_str(&format!(" — not searched: {}", frames_phrase(frames)));
    }
    line.push_str(&note_suffix(readiness));
    line.push_str("; only the stated condition was checked, not general app readiness. Re-observe with browser_snapshot before repeating a non-idempotent action.\n");
    line
}

/// Snapshots and selector waits see the page and its open shadow roots, not
/// the documents inside frames; say how many visible frames were left out.
fn frames_phrase(frames: u64) -> String {
    if frames == 1 { "1 embedded frame".to_string() } else { format!("{frames} embedded frames") }
}

/// Frames a snapshot could not search: Chrome would not reach them, or the
/// user's site rules do not allow them (`blocked` of them). An extension older
/// than this server searched no frame at all. Worded as the macOS server words it.
fn frames_note(frames: u64, blocked: u64) -> String {
    let rules = if blocked > 0 { format!(" ({blocked} of them not allowed by the user's site rules)") } else { String::new() };
    format!(
        "note: {} on the page {} not searched{rules} — controls inside {} not listed here; browser_screenshot shows the tab, frames included, without bringing it to front",
        frames_phrase(frames),
        if frames == 1 { "was" } else { "were" },
        if frames == 1 { "it are" } else { "them are" }
    )
}

/// browser_screenshot's caption: what was captured and how an image pixel
/// becomes a browser_click point. Worded as the macOS server words it.
fn describe_browser_screenshot(tab: i64, result: &Value) -> String {
    let number = |key: &str| result.get(key).and_then(Value::as_f64);
    let mut line = format!("tab {tab} as Chrome shows it, captured in the background");
    match (number("width"), number("height"), number("cssWidth"), number("cssHeight")) {
        // A full-page or element capture starts somewhere other than the
        // viewport's corner: `clip` is that corner in viewport CSS px.
        (Some(width), Some(height), Some(css_width), Some(css_height))
            if css_width > 0.0 && result.get("clip").is_some_and(Value::is_object) =>
        {
            let ratio = format!("{:.3}", width / css_width);
            let clip = &result["clip"];
            let cx = clip.get("x").and_then(Value::as_f64).unwrap_or(0.0).round() as i64;
            let cy = clip.get("y").and_then(Value::as_f64).unwrap_or(0.0).round() as i64;
            line.push_str(&format!(
                ": {}×{} CSS px starting at viewport point ({cx}, {cy}); image {}×{} px ({ratio} px per CSS px). \
                 To click something seen at image pixel (px, py): browser_click x = {cx} + px / {ratio}, \
                 y = {cy} + py / {ratio} (viewport CSS px; a point outside the viewport needs browser_scroll first). \
                 Prefer an index from browser_snapshot when the target is listed there.",
                css_width.round() as i64,
                css_height.round() as i64,
                width.round() as i64,
                height.round() as i64
            ));
        }
        (Some(width), Some(height), Some(css_width), Some(css_height)) if css_width > 0.0 => {
            let ratio = format!("{:.3}", width / css_width);
            line.push_str(&format!(
                ": page {}×{} CSS px; image {}×{} px ({ratio} px per CSS px). To click something seen at image pixel (px, py): \
                 browser_click x = px / {ratio}, y = py / {ratio}. Prefer an index from browser_snapshot when the target is listed there.",
                css_width.round() as i64,
                css_height.round() as i64,
                width.round() as i64,
                height.round() as i64
            ));
        }
        _ => line.push_str(" (the Chrome extension is older than this server, so the image's scale is not reported — update it and reload it at chrome://extensions)."),
    }
    if let Some(note) = result.get("note").and_then(Value::as_str) {
        line.push_str(&format!("\nnote: {note}"));
    }
    line
}

/// browser_read: the page text, and where to continue if it was cut off.
fn describe_read(result: &Value) -> String {
    let text = result.get("text").and_then(Value::as_str).unwrap_or("");
    let total = result.get("total").and_then(Value::as_u64).unwrap_or(0);
    let offset = result.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let end = result.get("end").and_then(Value::as_u64).unwrap_or(total);
    let mut out = format!(
        "{}  [{}]",
        result.get("title").and_then(Value::as_str).unwrap_or("?"),
        result.get("url").and_then(Value::as_str).unwrap_or("")
    );
    if let Some(matches) = result.get("matches").and_then(Value::as_u64) {
        out.push_str(&format!(
            "\n{matches} matching line{}",
            if matches == 1 { "" } else { "s" }
        ));
    }
    out.push_str("\n\n");
    out.push_str(if text.is_empty() && total == 0 { "(no readable text on this page)" } else { text });
    // Why an empty page is empty: not drawn, or text hidden by CSS (#63).
    if let Some(note) = result.get("note").and_then(Value::as_str) {
        out.push_str(&format!("\nnote: {note}"));
    }
    if let Some(frames) = result.get("frames").and_then(Value::as_u64).filter(|&n| n > 0) {
        out.push_str(&format!(
            "\nnote: {} on the page could not be read (gone, or not allowed by the user's site rules) — browser_screenshot shows the tab, frames included, without bringing it to front",
            frames_phrase(frames)
        ));
    }
    if offset > 0 || end < total {
        out.push_str(&format!("\n\n… showing characters {offset}–{end} of {total}"));
        if end < total {
            out.push_str(&format!("; call browser_read again with offset={end} for more"));
        }
    }
    if let Some(links) = result.get("links").and_then(Value::as_array) {
        out.push_str(&format!("\n\nlinks ({}):", links.len()));
        for link in links {
            out.push_str(&format!(
                "\n  {}  [{}]",
                link.get("text").and_then(Value::as_str).unwrap_or(""),
                link.get("href").and_then(Value::as_str).unwrap_or("")
            ));
        }
    }
    out
}

/// Largest value_file read: a secret, not a document.
const SECRET_FILE_MAX_BYTES: u64 = 8192;

/// The request_credentials fields as the extension gets them: rebuilt rather
/// than passed through, so only a value read here from an allowed secret file
/// ever reaches the extension as a field's value.
fn credential_fields(args: &Value, allowed: &[std::path::PathBuf]) -> Result<Value, String> {
    let Some(given) = args.get("fields").and_then(Value::as_array) else {
        return Ok(args.get("fields").cloned().unwrap_or(Value::Null));
    };
    let with_file = given.iter().filter(|field| field.get("value_file").is_some()).count();
    if with_file != 0 && with_file != given.len() {
        return Err("give value_file on every field or on none; the rest would need Chrome's prompt as well".into());
    }
    let mut out = Vec::new();
    for field in given {
        let mut entry = serde_json::Map::new();
        for key in ["index", "kind"] {
            if let Some(value) = field.get(key) {
                entry.insert(key.into(), value.clone());
            }
        }
        if let Some(file) = field.get("value_file") {
            let path = file.as_str().ok_or("value_file must be a string path")?;
            entry.insert("value".into(), Value::String(read_secret_file(path, allowed)?));
        }
        out.push(Value::Object(entry));
    }
    Ok(Value::Array(out))
}

/// Read a field's value_file, only from inside the identity's secretFileDirs.
/// Errors name the path, never anything read from it.
fn read_secret_file(path: &str, allowed: &[std::path::PathBuf]) -> Result<String, String> {
    if allowed.is_empty() {
        return Err("value_file is not available: the host app did not give this server a folder of secret files \
                    (secretFileDirs). Omit value_file to ask the user in Chrome's prompt"
            .into());
    }
    let given = std::path::Path::new(path);
    if !given.is_absolute() {
        return Err(format!("value_file must be an absolute path: {path}"));
    }
    let resolved = std::fs::canonicalize(given)
        .map_err(|_| format!("value_file {path} does not exist or is not a regular file (it may have expired)"))?;
    let inside = allowed
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .any(|root| resolved.starts_with(&root) && resolved != root);
    if !inside {
        return Err(format!(
            "value_file {path} is outside the folders the host app allows for secrets; only files its own secret prompt wrote can be used"
        ));
    }
    let meta = std::fs::metadata(&resolved)
        .map_err(|_| format!("value_file {path} does not exist or is not a regular file (it may have expired)"))?;
    if !meta.is_file() {
        return Err(format!("value_file {path} does not exist or is not a regular file (it may have expired)"));
    }
    if meta.len() > SECRET_FILE_MAX_BYTES {
        return Err(format!("value_file {path} is larger than {SECRET_FILE_MAX_BYTES} bytes; it is not a secret value"));
    }
    let bytes = std::fs::read(&resolved).map_err(|_| format!("value_file {path} could not be read"))?;
    let mut value = String::from_utf8(bytes).map_err(|_| format!("value_file {path} could not be read as text"))?;
    if value.ends_with("\r\n") {
        value.truncate(value.len() - 2);
    } else if value.ends_with('\n') {
        value.truncate(value.len() - 1);
    }
    Ok(value)
}

/// The prompt closed without an answer because the page made it moot.
fn describe_moot_credentials(moot: &str, origin: &str, tab: i64) -> String {
    let what = match moot {
        "filled-on-page" => format!(
            "the user filled the fields on the page in tab {tab} themselves (or a password manager did), so the prompt closed"
        ),
        "navigated" => format!(
            "the page in tab {tab} moved on while the prompt was open (the user may have signed in themselves), so the prompt closed"
        ),
        "fields-gone" => format!("the fields left the page in tab {tab} while the prompt was open, so the prompt closed"),
        "tab-closed" => {
            return format!("tab {tab} was closed while the sign-in prompt for {origin} was open; nothing was filled")
        }
        _ => "the sign-in prompt closed without an answer".to_string(),
    };
    format!(
        "{what} on {origin}; the values are not shown to you. Do not ask again for these fields: call browser_snapshot \
         to see where the page is, and submit the form yourself only if it is still waiting."
    )
}

/// browser_request_credentials: what happened, never what was typed.
fn describe_credentials(result: &Value, args: &Value) -> String {
    let origin = result.get("origin").and_then(Value::as_str).unwrap_or("the site");
    if result.get("timedOut").and_then(Value::as_bool) == Some(true) {
        return format!("the user did not answer the sign-in prompt for {origin} in time; nothing was filled");
    }
    if result.get("cancelled").and_then(Value::as_bool) == Some(true) {
        return format!("the user cancelled the sign-in prompt for {origin}; nothing was filled");
    }
    if let Some(reason) = result.get("failed").and_then(Value::as_str) {
        return format!("error: could not show the sign-in prompt: {reason}");
    }
    let tab = args.get("tab_id").and_then(Value::as_i64).unwrap_or(-1);
    if let Some(moot) = result.get("moot").and_then(Value::as_str) {
        return describe_moot_credentials(moot, origin, tab);
    }
    let ids = |key: &str| -> Vec<String> {
        result
            .get(key)
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_i64).map(|index| index.to_string()).collect())
            .unwrap_or_default()
    };
    let (filled, missing) = (ids("filled"), ids("missing"));
    let who = if result.get("fromHost").and_then(Value::as_bool) == Some(true) {
        "the host app's secret prompt filled"
    } else {
        "the user filled"
    };
    let mut line = format!(
        "{who} {} field{} on {origin} in tab {tab} (index {}); the values are not shown to you. Submit the form yourself, for example by clicking its sign-in button.",
        filled.len(),
        if filled.len() == 1 { "" } else { "s" },
        filled.join(", ")
    );
    if !missing.is_empty() {
        line.push_str(&format!(" Index {} had left the page and was not filled.", missing.join(", ")));
    }
    line
}

fn describe_tabs(result: &Value) -> String {
    let mut text = describe_open_tabs(result);
    // #93: which agent tabs went away lately, who closed each and why.
    let closed = result.get("recentlyClosed").and_then(Value::as_array).cloned().unwrap_or_default();
    if !closed.is_empty() {
        text.push_str("\nagent tabs closed in the last hour (newest first):");
        for entry in closed {
            let title = entry.get("title").and_then(Value::as_str).unwrap_or("");
            let url = entry.get("url").and_then(Value::as_str).unwrap_or("");
            let page = match (title.is_empty(), url.is_empty()) {
                (true, true) => String::new(),
                (false, true) => format!("  {title}"),
                (_, false) => format!("  {title}  [{url}]"),
            };
            text.push_str(&format!(
                "\n  tab_id={}{page} — {}",
                entry.get("tabId").and_then(Value::as_i64).unwrap_or(-1),
                entry.get("description").and_then(Value::as_str).unwrap_or("closed")
            ));
        }
    }
    text
}

fn describe_open_tabs(result: &Value) -> String {
    let tabs = result.get("tabs").and_then(Value::as_array).cloned().unwrap_or_default();
    let every_tab = result.get("scope").and_then(Value::as_str) == Some("all");
    if tabs.is_empty() {
        return if every_tab {
            "Chrome has no tabs open".to_string()
        } else {
            "the agent has no tabs open yet — call browser_open_tab".to_string()
        };
    }
    let count = format!("{} tab{}", tabs.len(), if tabs.len() == 1 { "" } else { "s" });
    let mut lines = vec![if every_tab {
        format!("every Chrome tab ({count}):")
    } else {
        format!("agent tab group ({count}):")
    }];
    for tab in tabs {
        let mut line = format!(
            "{}tab_id={}  {}  [{}]",
            if tab.get("active").and_then(Value::as_bool) == Some(true) {
                "* "
            } else {
                "  "
            },
            tab.get("tabId").and_then(Value::as_i64).unwrap_or(-1),
            tab.get("title").and_then(Value::as_str).unwrap_or(""),
            tab.get("url").and_then(Value::as_str).unwrap_or("")
        );
        // Only the whole-browser view mixes ownership, so only it needs the tag.
        if every_tab {
            let flag = |key: &str| tab.get(key).and_then(Value::as_bool);
            line.push_str(if flag("adopted") == Some(true) {
                "  (agent is driving this — the user's tab)"
            } else if flag("owned") == Some(true) {
                "  (agent's own tab)"
            } else if flag("sameSession") == Some(true) {
                "  (held by another server process with this session_id — browser_use_tab takes it back)"
            } else if flag("otherAgent") == Some(true) {
                "  (another agent's tab)"
            } else if flag("attachable") == Some(false) {
                "  (Chrome page — cannot be automated)"
            } else {
                "  (the user's — browser_use_tab to drive it)"
            });
        }
        lines.push(line);
    }
    if every_tab {
        lines.push("* = active in its window".to_string());
    }
    lines.join("\n")
}

/// The ready-made line the extension sends for scroll, drag, console, network
/// and evaluate. An extension older than this server does not know these
/// commands, so it never gets this far; an empty reply still reads sensibly.
fn extension_text(command: &str, result: &Value) -> String {
    result
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{command} ok"))
}

/// ` — note` for a reply that carries one (a dialog the action made the page
/// open, for instance), or nothing.
fn note_suffix(result: &Value) -> String {
    result
        .get("note")
        .and_then(Value::as_str)
        .map(|note| format!(" — {note}"))
        .unwrap_or_default()
}

/// A JavaScript dialog as the extension reports it: type, id, message, and a
/// prompt's default text. Worded as the macOS server words it.
fn dialog_phrase(dialog: &Value) -> String {
    let text = |key: &str| dialog.get(key).and_then(Value::as_str).unwrap_or("");
    let mut phrase = format!(
        "JavaScript {} dialog {}: \"{}\"",
        dialog.get("type").and_then(Value::as_str).unwrap_or("?"),
        dialog.get("id").and_then(Value::as_str).unwrap_or("?"),
        text("message")
    );
    if !text("defaultPrompt").is_empty() {
        phrase.push_str(&format!(" (default text \"{}\")", text("defaultPrompt")));
    }
    phrase
}

/// browser_handle_dialog: what was answered, and whether the page opened
/// another dialog straight after.
fn describe_handled_dialog(result: &Value, args: &Value) -> String {
    let tab = result
        .get("tabId")
        .and_then(Value::as_i64)
        .or_else(|| args.get("tab_id").and_then(Value::as_i64))
        .unwrap_or(-1);
    let verb = if result.get("action").and_then(Value::as_str) == Some("accept") { "accepted" } else { "dismissed" };
    let mut line = format!(
        "{verb} the dialog in tab {tab} — {}",
        result.get("dialog").map(dialog_phrase).unwrap_or_default()
    );
    if let Some(chars) = result.get("promptChars").and_then(Value::as_u64) {
        line.push_str(&format!(", entering {chars} character{}", if chars == 1 { "" } else { "s" }));
    } else if result.get("promptDefault").and_then(Value::as_bool) == Some(true) {
        line.push_str(", keeping its default text");
    }
    match result.get("next") {
        Some(next) => line.push_str(&format!(
            ". The page opened another at once: {} — it is paused until browser_handle_dialog answers that one too (dialog_id={})",
            dialog_phrase(next),
            next.get("id").and_then(Value::as_str).unwrap_or("?")
        )),
        None => line.push_str(". The page runs again; browser_snapshot to see it"),
    }
    line
}

/// browser_page_errors: the exceptions and console errors the page has logged
/// since it loaded (as far as Chrome kept them), and the failed requests since
/// the agent attached, oldest first. Worded as the macOS server words it.
fn describe_page_errors(result: &Value, args: &Value) -> String {
    let tab = result
        .get("tabId")
        .and_then(Value::as_i64)
        .or_else(|| args.get("tab_id").and_then(Value::as_i64))
        .unwrap_or(-1);
    let fresh = result.get("fresh").and_then(Value::as_bool) == Some(true);
    let requests = if fresh {
        "failed requests since the agent began watching it just now".to_string()
    } else {
        format!(
            "failed requests since the agent attached {} ago",
            result.get("since").and_then(Value::as_str).unwrap_or("?")
        )
    };
    // Why exceptions and console errors could not be read, when they could not.
    let note = result.get("note").and_then(Value::as_str);
    let entries = result.get("entries").and_then(Value::as_array).cloned().unwrap_or_default();
    if entries.is_empty() {
        if let Some(note) = note {
            return format!("no {requests} in tab {tab}\nnote: {note}");
        }
        let mut line = format!(
            "no problems in tab {tab}: no uncaught exceptions or console errors logged since the page loaded, and no {requests}"
        );
        if fresh {
            line.push_str(". A request that failed before then is not seen: repeat what went wrong, then call browser_page_errors again");
        }
        return line;
    }
    let mut header = format!(
        "{} problem{} in tab {tab}: exceptions and console errors the page has logged since it loaded (Chrome keeps a limited number), and {requests}",
        entries.len(),
        if entries.len() == 1 { "" } else { "s" }
    );
    let dropped = result.get("dropped").and_then(Value::as_u64).unwrap_or(0);
    if dropped > 0 {
        header.push_str(&format!(
            " ({dropped} older one{} dropped; the latest {} are kept)",
            if dropped == 1 { "" } else { "s" },
            result.get("limit").and_then(Value::as_u64).unwrap_or(50)
        ));
    }
    header.push_str(". URLs are shown without query strings or fragments:");
    let mut lines = vec![header];
    for entry in entries {
        let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("");
        let mut line = format!("  {} {} ago", text("kind"), text("ago"));
        if entry.get("earlier").and_then(Value::as_bool) == Some(true) {
            line.push_str(" (before the agent attached)");
        }
        line.push_str(&format!(": {}", text("text")));
        if !text("url").is_empty() {
            line.push_str(&format!("  [{}]", text("url")));
        }
        if let Some(repeats) = entry.get("repeats").and_then(Value::as_u64) {
            line.push_str(&format!(" (repeated {repeats} times)"));
        }
        lines.push(line);
    }
    if let Some(note) = note {
        lines.push(format!("note: {note}"));
    }
    lines.join("\n")
}

fn describe_snapshot(result: &Value) -> String {
    let mut lines = vec![format!(
        "{}  [{}]",
        result.get("title").and_then(Value::as_str).unwrap_or("?"),
        result.get("url").and_then(Value::as_str).unwrap_or("")
    )];
    // A page paused behind a JavaScript dialog: the dialog comes first.
    if let Some(dialog) = result.get("jsDialog") {
        lines.push(format!(
            "dialog open: {} — the page is paused until browser_handle_dialog answers it (dialog_id={})",
            dialog_phrase(dialog),
            dialog.get("id").and_then(Value::as_str).unwrap_or("?")
        ));
    }
    if let Some(total) = result.get("total").and_then(Value::as_u64) {
        let offset = result.get("offset").and_then(Value::as_u64).unwrap_or(0);
        let limit = result.get("limit").and_then(Value::as_u64).unwrap_or(250);
        let scope = result.get("scope").and_then(Value::as_str).unwrap_or("page");
        lines.push(format!("scope: {scope}; offset={offset}, limit={limit}, total={total}"));
        if let Some(dialog) = result.get("dialog").and_then(Value::as_str).filter(|name| !name.is_empty()) {
            lines.push(format!("dialog: \"{dialog}\" — only its controls are listed"));
        }
        if result.get("truncated").and_then(Value::as_bool) == Some(true) {
            if let Some(next) = result.get("nextOffset").and_then(Value::as_u64) {
                lines.push(format!("truncated — continue with browser_snapshot offset={next}, limit={limit} (same tab_id/session_id; unchanged UI keeps indices)"));
            }
        }
        if let Some(frames) = result.get("frames").and_then(Value::as_u64).filter(|&n| n > 0) {
            lines.push(frames_note(frames, result.get("framesBlocked").and_then(Value::as_u64).unwrap_or(0)));
        }
        if let Some(empty) = result.get("empty").and_then(Value::as_str) {
            lines.push(format!("note: {empty}"));
        }
        // A search says how much of the page it looked through.
        if let Some(note) = result.get("note").and_then(Value::as_str) {
            lines.push(format!("note: {note}"));
        }
    }
    for element in result
        .get("elements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let label = element.get("label").and_then(Value::as_str).unwrap_or("");
        // Checked, selected, disabled: what a person sees on the control.
        let state = element
            .get("state")
            .and_then(Value::as_str)
            .filter(|state| !state.is_empty())
            .map(|state| format!(" ({state})"))
            .unwrap_or_default();
        // An element inside a frame says which one, so a chat's Send is not
        // taken for the page's own.
        let frame = element
            .get("frame")
            .and_then(Value::as_str)
            .map(|frame| format!(" (in frame \"{frame}\")"))
            .unwrap_or_default();
        lines.push(format!(
            "  [{}] {}{}{state}{frame}{}",
            element.get("i").and_then(Value::as_i64).unwrap_or(-1),
            element.get("tag").and_then(Value::as_str).unwrap_or("?"),
            if label.is_empty() {
                String::new()
            } else {
                format!(" \"{label}\"")
            },
            if element.get("inView").and_then(Value::as_bool) == Some(false) {
                "  (scrolled out of view)"
            } else {
                ""
            }
        ));
    }
    lines.join("\n")
}

/// Relay mode: Chrome on stdio, the MCP server on the local socket.
///
/// Chrome frames each message with a 4-byte native-endian length; the socket
/// side is newline-delimited JSON, which keeps the server's reader trivial.
/// How long Chrome's native host waits for a bridge to connect to.
const HOST_CONNECT_WAIT: Duration = Duration::from_secs(3);

pub fn run_native_host() -> std::io::Result<()> {
    #[cfg(unix)]
    let path = bridge_socket_path().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no safe bridge socket path (HOME/XDG_RUNTIME_DIR unset or chmod failed)",
        )
    })?;
    #[cfg(windows)]
    let pipe = bridge_pipe_name();
    let connect = || {
        #[cfg(unix)]
        let name = path.as_os_str().to_fs_name::<GenericFilePath>()?;
        #[cfg(windows)]
        let name = pipe.as_str().to_ns_name::<GenericNamespaced>()?;
        Stream::connect(name)
    };
    // Chrome starts this host again a second after the last one ended, which
    // is often before the MCP servers left behind by an exited bridge owner
    // have bound the bridge again. Failing at once would push Chrome's next
    // try seconds further out, so wait for the next owner a moment (#116).
    let started = Instant::now();
    let stream = loop {
        match connect() {
            Ok(stream) => break stream,
            Err(_) if started.elapsed() < HOST_CONNECT_WAIT => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => return Err(error),
        }
    };
    let (recv, mut writer) = stream.split();

    // Server → Chrome.
    std::thread::spawn(move || {
        let reader = BufReader::new(recv);
        let mut stdout = std::io::stdout();
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let bytes = line.as_bytes();
            if stdout
                .write_all(&(bytes.len() as u32).to_ne_bytes())
                .and_then(|()| stdout.write_all(bytes))
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
        }
        // Chrome keeps stdin open for the native port, so backend EOF must end
        // this relay process too, or Chrome never observes disconnect and the
        // extension retains a dead port instead of reconnecting. Linux relays
        // block on stdin the same way Windows ones do.
        std::process::exit(0);
    });

    // Chrome → server.
    let mut stdin = std::io::stdin().lock();
    loop {
        let mut header = [0u8; 4];
        if std::io::Read::read_exact(&mut stdin, &mut header).is_err() {
            return Ok(());
        }
        let length = u32::from_ne_bytes(header) as usize;
        // Chrome caps messages well below this; a wild length means a desync.
        if length == 0 || length > 64 * 1024 * 1024 {
            return Ok(());
        }
        let mut body = vec![0u8; length];
        if std::io::Read::read_exact(&mut stdin, &mut body).is_err() {
            return Ok(());
        }
        writer.write_all(&body)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::{CALL_TIMEOUT, MAX_PEER_TIMEOUT, OwnerRecord, VERSION, bridge_diag, peer_timeout, timeout_message};
    use super::{BrowserBridge, CallError, Hub, Link, call_timeout, denied_step, check_upload_paths, credential_fields, describe, describe_browser_screenshot, describe_snapshot, describe_tabs, drop_connection, normalise, route};
    use interprocess::local_socket::traits::{Listener as _, Stream as _};
    use std::time::Instant;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn select_option_and_hover_say_what_happened() {
        let chosen = describe(
            "select_option",
            &json!({ "selected": ["Large"], "changed": true, "target": "[7] select \"Size\"" }),
            &json!({ "tab_id": 9, "index": 7, "values": ["large"] }),
        );
        assert_eq!(chosen, "[7] select \"Size\" in tab 9 now has \"Large\" selected — the page got its input and change events");
        let same = describe("select_option", &json!({ "selected": ["A", "B"], "changed": false, "target": "[2] select" }), &json!({ "tab_id": 9 }));
        assert!(same.contains("\"A\", \"B\" selected — it already had that"), "{same}");
        assert_eq!(normalise("select_option", &json!({ "tab_id": 9, "index": 7, "values": ["a"] }))["values"], json!(["a"]));

        let real = describe("hover", &json!({ "hovered": true, "route": "input", "target": "[3] a \"Products\"" }), &json!({ "tab_id": 4 }));
        assert_eq!(real, "hovered over [3] a \"Products\" in tab 4 with the real mouse pointer; nothing was pressed");
        let events = describe("hover", &json!({ "route": "page-events", "why": "the tab is in the background", "x": 10.4, "y": 20 }), &json!({ "tab_id": 4 }));
        assert!(events.starts_with("hovered over (10, 20) in tab 4 as page events (the tab is in the background)"), "{events}");
        let after = describe("hover", &json!({ "route": "input", "target": "[3] a", "snapshot": { "title": "Shop", "url": "https://shop.example/", "elements": [] } }), &json!({ "tab_id": 4 }));
        assert!(after.contains("page after the action"), "{after}");
    }

    #[test]
    fn read_shows_the_text_and_where_to_continue() {
        let text = describe(
            "read",
            &json!({ "title": "Docs", "url": "https://d.example/", "text": "# Intro\nHello", "offset": 0, "end": 13, "total": 40 }),
            &json!({ "tab_id": 3 }),
        );
        assert!(text.starts_with("Docs  [https://d.example/]"), "{text}");
        assert!(text.contains("# Intro\nHello"), "{text}");
        assert!(text.contains("offset=13"), "{text}");
    }

    #[test]
    fn a_complete_read_does_not_offer_more() {
        let text = describe(
            "read",
            &json!({ "title": "T", "url": "u", "text": "all", "offset": 0, "end": 3, "total": 3, "matches": 1, "links": [{ "text": "Home", "href": "https://h.example/" }] }),
            &json!({}),
        );
        assert!(!text.contains("offset="), "{text}");
        assert!(text.contains("1 matching line\n"), "{text}");
        assert!(text.contains("Home  [https://h.example/]"), "{text}");
    }

    #[test]
    fn an_empty_read_says_why_it_is_empty() {
        let text = describe(
            "read",
            &json!({ "title": "Call", "url": "u", "text": "", "offset": 0, "end": 0, "total": 0, "note": "Chrome is not drawing this tab" }),
            &json!({}),
        );
        assert!(text.contains("(no readable text on this page)\nnote: Chrome is not drawing this tab"), "{text}");
    }

    #[test]
    fn credentials_report_what_happened_but_never_values() {
        let args = json!({ "tab_id": 7, "fields": [{ "index": 2 }, { "index": 4 }] });
        let filled = describe("request_credentials", &json!({ "origin": "https://a.example", "filled": [2, 4], "missing": [] }), &args);
        assert!(filled.contains("filled 2 fields on https://a.example in tab 7"), "{filled}");
        assert!(filled.contains("not shown to you"), "{filled}");
        let cancelled = describe("request_credentials", &json!({ "origin": "https://a.example", "cancelled": true }), &args);
        assert!(cancelled.contains("cancelled"), "{cancelled}");
        let timed_out = describe("request_credentials", &json!({ "origin": "https://a.example", "timedOut": true }), &args);
        assert!(timed_out.contains("did not answer"), "{timed_out}");
        // The user typed into the page instead: the prompt closed, don't ask again.
        let moot = describe("request_credentials", &json!({ "origin": "https://a.example", "moot": "filled-on-page" }), &args);
        assert!(moot.contains("filled the fields on the page"), "{moot}");
        assert!(moot.contains("Do not ask again"), "{moot}");
        let host = describe("request_credentials", &json!({ "origin": "https://a.example", "filled": [2], "missing": [], "fromHost": true }), &args);
        assert!(host.starts_with("the host app's secret prompt filled 1 field"), "{host}");
    }

    #[test]
    fn value_file_reads_only_inside_the_host_secret_folders() {
        let root = std::env::temp_dir().join(format!("cu-secret-files-{}", std::process::id()));
        let allowed = root.join("files");
        let outside = root.join("elsewhere");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let good = allowed.join("code");
        std::fs::write(&good, "481516\n").unwrap();
        let stray = outside.join("id_rsa");
        std::fs::write(&stray, "PRIVATE").unwrap();
        let dirs = vec![allowed.clone()];
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();

        let fields = credential_fields(&json!({ "fields": [{ "index": 3, "value_file": path(&good), "extra": 1 }] }), &dirs).unwrap();
        assert_eq!(fields, json!([{ "index": 3, "value": "481516" }]), "trailing newline dropped, unknown keys not passed on");

        let refused = credential_fields(&json!({ "fields": [{ "index": 3, "value_file": path(&stray) }] }), &dirs).unwrap_err();
        assert!(refused.contains("outside the folders"), "{refused}");
        assert!(!refused.contains("PRIVATE"));
        // A `..` escape resolves outside too.
        let dotdot = allowed.join("..").join("elsewhere").join("id_rsa");
        assert!(credential_fields(&json!({ "fields": [{ "index": 3, "value_file": path(&dotdot) }] }), &dirs).is_err());
        // No folders configured: no file is read at all.
        let none = credential_fields(&json!({ "fields": [{ "index": 3, "value_file": path(&good) }] }), &[]).unwrap_err();
        assert!(none.contains("not available"), "{none}");
        // All or none.
        let mixed = credential_fields(&json!({ "fields": [{ "index": 1 }, { "index": 3, "value_file": path(&good) }] }), &dirs).unwrap_err();
        assert!(mixed.contains("every field or on none"), "{mixed}");
        // Without value_file the model cannot smuggle a value of its own through.
        let plain = credential_fields(&json!({ "fields": [{ "index": 1, "kind": "code", "value": "x" }] }), &dirs).unwrap();
        assert_eq!(plain, json!([{ "index": 1, "kind": "code" }]));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_action_with_return_state_carries_the_new_page() {
        let text = describe(
            "click",
            &json!({ "snapshot": { "title": "Next", "url": "https://n.example/", "elements": [{ "i": 0, "tag": "button", "label": "Go", "inView": true }] } }),
            &json!({ "tab_id": 5 }),
        );
        assert!(text.starts_with("clicked in tab 5"), "{text}");
        assert!(text.contains("page after the action"), "{text}");
        assert!(text.contains("[0] button \"Go\""), "{text}");
    }

    #[test]
    fn an_indexed_click_says_what_it_pressed_and_how() {
        let args = json!({ "tab_id": 5, "index": 12 });
        let real = describe("click", &json!({ "route": "input", "target": "[12] div \"More\"" }), &args);
        assert_eq!(real, "clicked in tab 5 — [12] div \"More\", with real mouse input");
        let events = describe(
            "click",
            &json!({ "route": "page-events", "why": "the tab is in the background", "target": "[12] div \"More\"" }),
            &args,
        );
        assert_eq!(events, "clicked in tab 5 — [12] div \"More\", as page events (the tab is in the background)");
        // An older extension sends neither.
        assert_eq!(describe("click", &json!({}), &args), "clicked in tab 5");
    }

    #[test]
    fn new_arguments_reach_the_extension_under_its_names() {
        let params = normalise(
            "read",
            &json!({ "tab_id": 1, "query": "price", "max_chars": 500, "offset": 20, "include_links": true, "return_state": true, "timeout_seconds": 99999 }),
        );
        assert_eq!(params["maxChars"], json!(500));
        assert_eq!(params["includeLinks"], json!(true));
        assert_eq!(params["returnState"], json!(true));
        assert_eq!(params["query"], json!("price"));
        assert_eq!(params["timeoutMs"], json!(600_000), "the wait is capped");
    }

    #[test]
    fn readiness_arguments_and_headroom_reach_every_stateful_browser_command() {
        let args = json!({ "tab_id": 1, "return_state": true, "wait_for_selector": "[role=dialog] button", "wait_timeout_ms": 10000 });
        for command in ["click", "type", "press", "navigate", "snapshot"] {
            let params = normalise(command, &args);
            assert_eq!(params["waitForSelector"], args["wait_for_selector"]);
            assert_eq!(params["waitTimeoutMs"], json!(10000));
            assert_eq!(call_timeout(command, &args, false), Duration::from_secs(35));
        }
        assert_eq!(call_timeout("snapshot", &json!({ "wait_for_selector": "#ready" }), false), Duration::from_secs(35));
        // Invalid values are preserved for extension validation before acting.
        assert_eq!(normalise("click", &json!({ "wait_timeout_ms": -1 }))["waitTimeoutMs"], json!(-1));
    }

    #[test]
    fn readiness_status_survives_action_and_snapshot_text_rendering() {
        for status in ["met", "timeout", "error", "not_requested"] {
            let readiness = json!({ "status": status, "condition": "visible_selector", "selector": "#ready", "elapsedMs": 100, "error": "invalid CSS selector" });
            let snapshot = json!({ "title": "Current", "url": "https://s.example", "elements": [] });
            let action = describe("click", &json!({ "ok": true, "snapshot": snapshot, "readiness": readiness }), &json!({ "tab_id": 1 }));
            assert!(action.starts_with("clicked in tab 1"), "{action}");
            let observation = describe("snapshot", &json!({ "title": "Current", "elements": [], "readiness": readiness }), &json!({}));
            for text in [action, observation] {
                assert!(text.contains(&format!("readiness: {status} (visible_selector, 100 ms)")), "{text}");
                assert!(text.contains("selector=#ready"), "{text}");
                assert!(text.contains("invalid CSS selector"), "{text}");
                assert!(text.contains("Re-observe with browser_snapshot"), "{text}");
            }
        }
    }

    #[test]
    fn prompts_get_more_time_than_plain_commands() {
        assert_eq!(call_timeout("click", &json!({}), false), Duration::from_secs(20));
        assert!(call_timeout("request_credentials", &json!({ "timeout_seconds": 300 }), false) > Duration::from_secs(300));
        assert!(call_timeout("click", &json!({}), true) > Duration::from_secs(120));
        assert!(call_timeout("navigate", &json!({ "return_state": true }), false) > Duration::from_secs(20));
    }

    // #103: an owner waited only 20 s on a peer's credential prompt, so the
    // agent was told it timed out while the prompt was still open.
    #[test]
    fn an_owner_waits_as_long_as_the_peer_asked() {
        let longest = call_timeout("request_credentials", &json!({ "timeout_seconds": 600, "return_state": true }), true);
        let asked = json!({ "id": 1, "command": "request_credentials", "timeoutMs": longest.as_millis() as u64 });
        assert_eq!(peer_timeout(&asked), longest);
        assert!(longest <= MAX_PEER_TIMEOUT);
        assert_eq!(peer_timeout(&json!({ "id": 1, "command": "click" })), CALL_TIMEOUT);
        assert_eq!(peer_timeout(&json!({ "timeoutMs": 5 })), CALL_TIMEOUT);
        assert_eq!(peer_timeout(&json!({ "timeoutMs": u64::MAX })), MAX_PEER_TIMEOUT);
    }

    #[test]
    fn a_timeout_says_it_was_not_the_users_answer_and_what_to_do() {
        let credentials = timeout_message("request_credentials", Duration::from_secs(615));
        assert!(credentials.contains("within 615 s"), "{credentials}");
        assert!(credentials.contains("not the user's answer"), "{credentials}");
        assert!(credentials.contains("may still be open in Chrome"), "{credentials}");
        assert!(credentials.contains("chrome://extensions"), "{credentials}");
        let click = timeout_message("click", Duration::from_secs(20));
        assert!(!click.contains("user's answer"), "{click}");
        assert!(click.contains("another session_id"), "{click}");
    }

    /// A pipe that records each write it gets, and breaks after `accepts` of them.
    struct FakePipe {
        writes: Vec<Vec<u8>>,
        accepts: usize,
        refused: usize,
    }

    impl FakePipe {
        fn new(accepts: usize) -> Self {
            Self { writes: Vec::new(), accepts, refused: 0 }
        }
    }

    impl std::io::Write for FakePipe {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.writes.len() == self.accepts {
                self.refused += 1;
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.writes.push(bytes.to_vec());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_message_of_many_fragments_reaches_the_pipe_in_one_write() {
        let elements: Vec<_> = (0..250)
            .map(|i| json!({ "i": i, "tag": "button", "label": format!("Item {i} \"open\"\nnow"), "inView": true }))
            .collect();
        let message = json!({ "id": 7, "ok": true, "result": { "elements": elements } });
        let mut pipe = FakePipe::new(usize::MAX);
        super::write_message(&mut pipe, &message).unwrap();
        assert_eq!(pipe.writes.len(), 1);
        let line = String::from_utf8(pipe.writes.concat()).unwrap();
        assert_eq!(line, format!("{message}\n"));
        assert_eq!(line.matches('\n').count(), 1, "the reader splits messages at newlines");
    }

    #[test]
    fn a_long_string_passes_through_whole_and_the_newline_comes_last() {
        let data = "iVBO".repeat(250_000);
        let message = json!({ "id": 7, "ok": true, "result": { "data": data, "mimeType": "image/png" } });
        let mut pipe = FakePipe::new(usize::MAX);
        super::write_message(&mut pipe, &message).unwrap();
        assert!(pipe.writes.iter().any(|bytes| bytes == data.as_bytes()), "the image was cut up or copied");
        assert!(pipe.writes.len() <= 3, "{} writes", pipe.writes.len());
        assert_eq!(pipe.writes.concat(), format!("{message}\n").into_bytes());
    }

    #[test]
    fn nothing_more_is_sent_after_a_write_fails() {
        // More than one buffer of short strings, so a second write is due.
        let message = json!({ "words": vec!["word"; 20_000] });
        let mut pipe = FakePipe::new(1);
        assert!(super::write_message(&mut pipe, &message).is_err());
        assert_eq!(pipe.refused, 1, "the failed write was tried again");
        assert!(!pipe.writes.concat().contains(&b'\n'), "a cut-off message must not look complete");
    }

    /// A connected local socket pair: (the peer's end, the owner's end).
    fn socket_pair() -> (super::Stream, super::Stream) {
        use super::ListenerOptions;
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique = format!("munim-cu-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        #[cfg(windows)]
        let name = || unique.as_str().to_ns_name::<super::GenericNamespaced>().unwrap();
        #[cfg(unix)]
        let path = std::env::temp_dir().join(format!("{unique}.sock"));
        #[cfg(unix)]
        let name = || path.as_os_str().to_fs_name::<super::GenericFilePath>().unwrap();
        #[cfg(windows)]
        use super::ToNsName as _;
        #[cfg(unix)]
        use super::ToFsName as _;
        let listener = ListenerOptions::new().name(name()).create_sync().unwrap();
        let near = super::Stream::connect(name()).unwrap();
        let far = listener.accept().unwrap();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&path);
        (near, far)
    }

    /// Join `hub` to a fake owner, as `run_bridge` does, on a thread.
    fn join_owner(hub: &std::sync::Arc<Hub>, owner: u32) -> (super::Stream, std::thread::JoinHandle<()>) {
        let (near, far) = socket_pair();
        let peer = std::sync::Arc::clone(hub);
        let follower = std::thread::spawn(move || super::follow_owner(&peer, near, Some(owner)));
        super::wait_until(Duration::from_secs(5), || hub.has_rpc());
        (far, follower)
    }

    /// The fake owner reads one request line.
    fn read_request(reader: &mut impl std::io::BufRead) -> serde_json::Value {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    // #116: the owner exits while a look is on its way; the look is sent to
    // the next owner instead of failing.
    #[test]
    fn a_look_cut_off_by_the_owner_exiting_is_answered_by_the_next_owner() {
        use std::io::{BufReader, Write};
        let hub = Hub::new();
        let (first, follower) = join_owner(&hub, 4242);
        let peer = std::sync::Arc::clone(&hub);
        let owners = std::thread::spawn(move || {
            // The first owner takes the request and exits without answering.
            let (recv, send) = first.split();
            let mut reader = BufReader::new(recv);
            let taken = read_request(&mut reader);
            drop((reader, send));
            follower.join().unwrap();
            assert!(peer.handing_over().is_some(), "the peer knows the bridge is changing hands");
            // The next owner comes up a moment later and answers.
            std::thread::sleep(Duration::from_millis(300));
            let (next, follower) = join_owner(&peer, 5151);
            let (recv, mut send) = next.split();
            let mut reader = BufReader::new(recv);
            let resent = read_request(&mut reader);
            writeln!(send, "{}", json!({ "id": resent["id"], "ok": true, "result": { "tabs": [] } })).unwrap();
            (taken, resent, reader, send, follower)
        });
        let started = Instant::now();
        let result = hub.call("list_tabs", json!({ "clientId": "c1" }), Duration::from_secs(5));
        assert_eq!(result.unwrap(), json!({ "tabs": [] }));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        // Bound whole: the next owner's end stays open until the checks are done.
        let (taken, resent, _reader, _send, _follower) = owners.join().unwrap();
        assert_eq!(taken["command"], "list_tabs");
        assert_eq!(resent["command"], "list_tabs");
        assert_eq!(resent["params"]["clientId"], "c1");
        assert!(hub.handing_over().is_none());
    }

    // #116: an action the owner may have passed on is never sent twice; the
    // error waits for the bridge to come back, so the check it asks for works.
    #[test]
    fn an_action_cut_off_by_the_owner_exiting_is_reported_once_the_bridge_is_back() {
        use std::io::BufReader;
        let hub = Hub::new();
        let (first, follower) = join_owner(&hub, 4242);
        let peer = std::sync::Arc::clone(&hub);
        let owners = std::thread::spawn(move || {
            let (recv, send) = first.split();
            let mut reader = BufReader::new(recv);
            let taken = read_request(&mut reader);
            drop((reader, send));
            follower.join().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            // The next owner never answers: a click sent to it again would
            // end in a timeout, not in the owner-gone error.
            let (next, follower) = join_owner(&peer, 5151);
            (taken, next, follower)
        });
        let error = hub.call("click", json!({}), Duration::from_secs(2)).unwrap_err();
        assert!(matches!(error, CallError::Link(Link::OwnerGone)), "{error:?}");
        let message = hub.explain("click", &json!({}), error);
        assert!(message.contains("another MCP server (pid 4242)"), "{message}");
        assert!(message.contains("The bridge is back: this server now reaches Chrome through pid 5151"), "{message}");
        assert!(message.contains("may or may not have happened") && message.contains("browser_snapshot"), "{message}");
        assert!(message.contains("Do not end processes"), "{message}");
        let (taken, ..) = owners.join().unwrap();
        assert_eq!(taken["command"], "click");
    }

    // #116: a call made while the bridge changes hands waits for it, and one
    // that still finds no link says so instead of listing processes to end.
    #[test]
    fn a_call_during_a_handover_waits_and_says_to_retry_not_to_end_anything() {
        let hub = Hub::new();
        *super::lock(&hub.owner_left) = Some((Instant::now() - Duration::from_secs(3), Some(4242)));
        let error = hub.explain("screenshot", &json!({ "session_id": "s1" }), CallError::Link(Link::NoHost));
        assert!(error.contains("through another MCP server (pid 4242) that owned the browser bridge"), "{error}");
        assert!(error.contains("exited 3s ago. The bridge is changing hands"), "{error}");
        assert!(error.contains("retry in a few seconds") && error.contains("Do not end processes"), "{error}");
        assert!(!error.contains("end pid") && !error.contains("left no record"), "{error}");

        let peer = std::sync::Arc::clone(&hub);
        let joiner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            join_owner(&peer, 5151)
        });
        let started = Instant::now();
        hub.await_startup();
        let waited = started.elapsed();
        assert!(hub.connected(), "waited {waited:?} without a link");
        assert!(waited >= Duration::from_millis(400) && waited < Duration::from_secs(5), "{waited:?}");
        drop(joiner.join().unwrap());

        // Long after the owner left, it is no longer a handover.
        let hub = Hub::new();
        *super::lock(&hub.owner_left) = Some((Instant::now() - Duration::from_secs(300), Some(4242)));
        assert!(hub.handing_over().is_none());
        let started = Instant::now();
        hub.await_startup();
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn an_unconnected_bridge_points_at_the_working_alternative() {
        let mut bridge = BrowserBridge::inert();
        let error = bridge.call("open_tab", &json!({})).unwrap_err();

        assert!(error.contains("browser_open_tab"), "names the tool: {error}");
        assert!(error.contains("get_app_state"), "offers a path: {error}");
    }

    // #84: an owner that refused this server is named with its context, and
    // an older one is told apart from a real sandbox boundary.
    #[test]
    fn a_refusing_owner_says_whether_ending_or_updating_it_helps() {
        let old = crate::bridge_diag::OwnerRecord {
            pid: 47748,
            version: "0.14.1".into(),
            exe: String::new(),
            started_unix: 0,
            extension_connected: false,
            host_connections: 0,
            peer_endpoint: true,
            context: String::new(),
        };
        let step = denied_step(&old);
        assert!(step.contains("munim-computer-use 0.14.1") && step.contains("0.14.2 or later"), "{step}");
        assert!(step.contains("elevated (as administrator) or sandboxed"), "{step}");
        assert!(step.contains("Ending pid 47748") && step.contains("retries every 2 seconds"), "{step}");

        let sandboxed = crate::bridge_diag::OwnerRecord {
            version: "0.14.2".into(),
            context: "with a restricted (sandboxed) token".into(),
            ..old
        };
        let step = denied_step(&sandboxed);
        assert!(step.contains("pid 47748 runs with a restricted (sandboxed) token"), "{step}");
        assert!(!step.contains("0.14.2 or later"), "an up-to-date owner is not told to update: {step}");
    }

    #[cfg(windows)]
    #[test]
    fn the_bridge_pipes_admit_this_user_whatever_its_elevation() {
        let sddl = super::pipe_security_sddl().expect("this user's SID");
        assert!(sddl.starts_with("D:P(A;;GA;;;SY)(A;;GA;;;S-1-"), "{sddl}");
        assert!(!sddl.contains(";BA)") && !sddl.contains(";WD)"), "no group or everyone entries: {sddl}");
    }

    // #28: the owner of the bridge says so, and how long Chrome has been away.
    #[test]
    fn an_owner_without_a_native_host_says_which_link_is_missing() {
        let hub = Hub::new();
        *super::lock(&hub.owned_since) = Some(Instant::now() - Duration::from_secs(300));
        let error = hub.explain("open_tab", &json!({ "session_id": "acceptance" }), CallError::Link(Link::NoHost));
        assert!(error.contains(&format!("(pid {}) owns the browser bridge", std::process::id())), "{error}");
        assert!(error.contains("none has connected since it took the bridge 5m ago"), "{error}");
        assert!(error.contains("session_id \"acceptance\" is not the cause"), "{error}");
        assert!(error.contains("check-native-host") && error.contains("chrome://extensions"), "{error}");

        {
            let mut host = super::lock(&hub.host);
            host.connections = 2;
            host.changed_at = Some(Instant::now() - Duration::from_secs(12));
        }
        let error = hub.explain("open_tab", &json!({}), CallError::Link(Link::NoHost));
        assert!(error.contains("the last one disconnected 12s ago, after 2 connections"), "{error}");
        assert!(!error.contains("session_id"), "no session, no session note: {error}");
    }

    // #91: just after taking the bridge, a missing extension is expected, and
    // the reply says to wait, not to end processes or reload the extension.
    #[test]
    fn a_fresh_owner_without_a_native_host_says_to_wait_not_to_end_anything() {
        let hub = Hub::new();
        *super::lock(&hub.owned_since) = Some(Instant::now() - Duration::from_secs(14));
        let error = hub.explain("snapshot", &json!({}), CallError::Link(Link::NoHost));
        assert!(error.contains("took the browser bridge 14s ago, and Chrome's extension has not connected"), "{error}");
        assert!(error.contains("Wait 30 seconds and retry"), "{error}");
        assert!(error.contains("Do not end processes or reload the extension"), "{error}");
        assert!(error.contains("browser_list_tabs with all=true") && error.contains("browser_use_tab"), "{error}");
        // Once Chrome has connected, a later loss is not startup any more.
        super::lock(&hub.host).connections = 1;
        assert!(hub.starting_up().is_none());
        // Nor is an owner past the grace period.
        super::lock(&hub.host).connections = 0;
        *super::lock(&hub.owned_since) = Some(Instant::now() - Duration::from_secs(300));
        assert!(hub.starting_up().is_none());
    }

    #[test]
    fn a_peer_call_to_a_fresh_owner_waits_for_chrome_within_its_own_time() {
        let hub = Hub::new();
        *super::lock(&hub.owned_since) = Some(Instant::now());
        let started = Instant::now();
        let error = hub.direct_call("snapshot", json!({}), Duration::from_secs(2)).unwrap_err();
        let waited = started.elapsed();
        assert!(matches!(error, CallError::Link(Link::NoHost)));
        assert!(waited >= Duration::from_millis(900) && waited < Duration::from_secs(3), "{waited:?}");
        // A settled owner answers at once.
        *super::lock(&hub.owned_since) = Some(Instant::now() - Duration::from_secs(300));
        let started = Instant::now();
        let _ = hub.direct_call("snapshot", json!({}), Duration::from_secs(2));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn an_owner_record_is_starting_up_only_while_fresh_and_unconnected() {
        let record = |age: u64, connected: bool, connections: u32| OwnerRecord {
            pid: 1,
            version: VERSION.into(),
            exe: String::new(),
            started_unix: bridge_diag::unix_now() - age,
            extension_connected: connected,
            host_connections: connections,
            peer_endpoint: true,
            context: String::new(),
        };
        assert_eq!(record(14, false, 0).starting_up(), Some(14));
        assert_eq!(record(300, false, 0).starting_up(), None);
        assert_eq!(record(14, true, 1).starting_up(), None);
        assert_eq!(record(14, false, 2).starting_up(), None);
    }

    // #28: the reported case — a peer whose owner has no extension connection.
    #[test]
    fn a_peer_names_the_bridge_owner_that_cannot_reach_chrome() {
        let hub = Hub::new();
        let (waiter, reply) = std::sync::mpsc::sync_channel(1);
        super::lock(&hub.rpc_pending).insert(9, waiter);
        let line = json!({
            "id": 9,
            "ok": false,
            "error": "Chrome's native host is not connected to it — none has connected since it took the bridge 2h ago",
            "link": { "kind": "no_host", "pid": 4242, "version": "0.6.1" },
        });
        route(&hub.rpc_pending, &line.to_string(), true);
        let error = hub.explain("open_tab", &json!({ "session_id": "s1" }), reply.recv().unwrap().unwrap_err());
        assert!(error.contains("through the browser bridge owner (pid 4242, munim-computer-use 0.6.1"), "{error}");
        assert!(error.contains("none has connected since it took the bridge 2h ago"), "{error}");
        assert!(error.contains("If pid 4242 is a stale MCP server"), "{error}");
        assert!(error.contains("session_id \"s1\" is not the cause"), "{error}");
        // #118: Chrome may only be at its profile chooser; that comes first.
        let chooser = error.find("Who's using Chrome?").expect("profile chooser step");
        assert!(chooser < error.find("is a stale MCP server").unwrap(), "{error}");
    }

    // #118: with Chrome closed, a missing native host is not a broken bridge,
    // and the step is to open Chrome, not to end processes or reload anything.
    #[test]
    fn chrome_closed_says_open_chrome_not_end_processes() {
        super::TEST_BROWSER_CLOSED.with(|closed| closed.set(true));
        let hub = Hub::new();
        *super::lock(&hub.owned_since) = Some(Instant::now() - Duration::from_secs(300));
        let error = hub.explain("list_tabs", &json!({}), CallError::Link(Link::NoHost));
        assert!(error.contains("no Chrome (or other Chromium browser) is running"), "{error}");
        assert!(error.contains("launch_app \"Google Chrome\"") && error.contains("Who's using Chrome?"), "{error}");
        assert!(error.contains("Do not end processes or reload the extension"), "{error}");
        assert!(!error.contains("chrome://extensions") && !error.contains("stale"), "{error}");

        // The same through a peer, whose owner reports no native host.
        let peer = Hub::new();
        let (waiter, reply) = std::sync::mpsc::sync_channel(1);
        super::lock(&peer.rpc_pending).insert(4, waiter);
        let line = json!({
            "id": 4,
            "ok": false,
            "error": "Chrome's native host is not connected to it — none has connected since it took the bridge 9m ago",
            "link": { "kind": "no_host", "pid": 2784, "version": VERSION },
        });
        route(&peer.rpc_pending, &line.to_string(), true);
        let error = peer.explain("open_tab", &json!({}), reply.recv().unwrap().unwrap_err());
        assert!(error.contains("pid 2784 has no connection from Chrome because Chrome is not open"), "{error}");
        assert!(!error.contains("ending it") && !error.contains("chrome://extensions"), "{error}");
        super::TEST_BROWSER_CLOSED.with(|closed| closed.set(false));
    }

    #[test]
    fn an_old_owners_bare_disconnect_is_still_read_as_a_link_error() {
        let hub = Hub::new();
        let (waiter, reply) = std::sync::mpsc::sync_channel(1);
        super::lock(&hub.rpc_pending).insert(3, waiter);
        route(&hub.rpc_pending, r#"{"id":3,"ok":false,"error":"the extension disconnected"}"#, true);
        let error = hub.explain("open_tab", &json!({}), reply.recv().unwrap().unwrap_err());
        assert!(error.contains("through the browser bridge owner (another MCP server)"), "{error}");
        assert!(error.contains("next: retry once. If it fails the same way"), "{error}");
    }

    #[test]
    fn extension_errors_pass_through_unchanged() {
        let hub = Hub::new();
        let (waiter, reply) = std::sync::mpsc::sync_channel(1);
        super::lock(&hub.pending).insert(1, waiter);
        // A link-shaped field from the extension itself is not an owner's report.
        route(&hub.pending, r#"{"id":1,"ok":false,"error":"no agent tab 5","link":{"kind":"no_host"}}"#, false);
        let error = hub.explain("close_tab", &json!({}), reply.recv().unwrap().unwrap_err());
        assert_eq!(error, "no agent tab 5");
    }

    #[test]
    fn a_host_lost_mid_call_wakes_the_call_and_says_to_retry_once() {
        let hub = Hub::new();
        *super::lock(&hub.owned_since) = Some(Instant::now());
        let (waiter, reply) = std::sync::mpsc::sync_channel(1);
        super::lock(&hub.pending).insert(1, waiter);
        drop_connection(&hub.extension, &hub.pending, &Link::HostDropped);
        let error = hub.explain("click", &json!({}), reply.recv().unwrap().unwrap_err());
        assert!(error.contains("disconnected from this MCP server"), "{error}");
        assert!(error.contains("retry once") && error.contains("browser_snapshot"), "{error}");
    }

    #[test]
    fn ages_read_at_a_glance() {
        assert_eq!(super::ago(Duration::from_secs(12)), "12s");
        assert_eq!(super::ago(Duration::from_secs(300)), "5m");
        assert_eq!(super::ago(Duration::from_secs(7200)), "2h");
    }

    #[test]
    fn new_0_19_arguments_reach_the_extension_in_camel_case() {
        let params = normalise(
            "drag",
            &json!({
                "tab_id": 3, "from_index": 1, "from_x": 2.5, "from_y": 3.5, "to_index": 4, "to_x": 5, "to_y": 6,
                "steps": 9, "button": "right", "click_count": 2, "full_page": true, "direction": "up", "amount": 3,
                "to": "bottom", "levels": ["error"], "pattern": "boom", "filter": "/api", "failed_only": true,
                "types": ["xhr"], "request_id": "12.3", "include_body": true, "max_chars": 500, "expression": "1+1",
                "timeout_ms": 2000, "wait_for_text": "Done", "wait_for_text_gone": "Loading", "action": "back",
                "query": "Save", "text": "hi"
            }),
        );
        for (key, value) in [
            ("tabId", json!(3)), ("fromIndex", json!(1)), ("fromX", json!(2.5)), ("fromY", json!(3.5)),
            ("toIndex", json!(4)), ("toX", json!(5)), ("toY", json!(6)), ("steps", json!(9)), ("button", json!("right")),
            ("clickCount", json!(2)), ("fullPage", json!(true)), ("direction", json!("up")), ("amount", json!(3)),
            ("to", json!("bottom")), ("levels", json!(["error"])), ("pattern", json!("boom")), ("filter", json!("/api")),
            ("failedOnly", json!(true)), ("types", json!(["xhr"])), ("requestId", json!("12.3")),
            ("includeBody", json!(true)), ("maxChars", json!(500)), ("expression", json!("1+1")),
            ("timeoutMs", json!(2000)), ("waitForText", json!("Done")), ("waitForTextGone", json!("Loading")),
            ("action", json!("back")), ("query", json!("Save")),
            ("text", json!("hi")),
        ] {
            assert_eq!(params[key], value, "{key}");
        }
        for snake in ["from_index", "click_count", "full_page", "failed_only", "request_id", "include_body", "timeout_ms", "wait_for_text"] {
            assert!(params.get(snake).is_none(), "{snake} leaked through");
        }
    }

    #[test]
    fn readiness_conditions_are_checked_before_sending() {
        use super::check_arguments;
        let two = check_arguments("snapshot", &json!({ "wait_for_selector": "#a", "wait_for_text": "Done" })).unwrap_err();
        assert!(two.contains("at most one"), "{two}");
        // null means absent, so it does not count as a second condition.
        assert!(check_arguments("snapshot", &json!({ "wait_for_selector": "#a", "wait_for_text": null })).is_ok());
        assert!(check_arguments("snapshot", &json!({ "wait_for_text_gone": "Loading…" })).is_ok());
        let long = "x".repeat(501);
        assert!(check_arguments("snapshot", &json!({ "wait_for_text": long })).unwrap_err().contains("at most 500"));
        assert!(check_arguments("snapshot", &json!({ "wait_for_text": "  " })).is_err());
        assert!(check_arguments("snapshot", &json!({ "wait_for_text": 7 })).is_err());
        let action = check_arguments("scroll", &json!({ "wait_for_text": "More" })).unwrap_err();
        assert_eq!(action, "wait_for_text requires return_state=true on actions");
        assert!(check_arguments("drag", &json!({ "wait_for_text_gone": "Saving", "return_state": true })).is_ok());
        // Read-only commands take no readiness and are left to the extension.
        assert!(check_arguments("console", &json!({})).is_ok());
    }

    #[test]
    fn navigate_takes_url_or_a_history_action() {
        use super::check_arguments;
        assert!(check_arguments("navigate", &json!({ "url": "https://a.test" })).is_ok());
        assert!(check_arguments("navigate", &json!({ "url": "https://a.test", "action": "url" })).is_ok());
        assert!(check_arguments("navigate", &json!({ "action": "back" })).is_ok());
        assert!(check_arguments("navigate", &json!({ "action": "reload", "url": null })).is_ok());
        assert!(check_arguments("navigate", &json!({})).unwrap_err().contains("missing required argument 'url'"));
        assert!(check_arguments("navigate", &json!({ "action": "url" })).is_err());
        let both = check_arguments("navigate", &json!({ "action": "forward", "url": "https://a.test" })).unwrap_err();
        assert!(both.contains("only for action url"), "{both}");
        assert!(check_arguments("navigate", &json!({ "action": "sideways" })).unwrap_err().contains("url, back, forward or reload"));
    }

    #[test]
    fn new_commands_print_the_extensions_own_words() {
        for command in ["console", "network", "evaluate"] {
            let line = describe(command, &json!({ "text": format!("{command}: 2 entries") }), &json!({ "tab_id": 1 }));
            assert_eq!(line, format!("{command}: 2 entries"));
        }
        assert_eq!(describe("network", &json!({}), &json!({})), "network ok");
        let scrolled = describe("scroll", &json!({ "text": "scrolled the page down 500 px — at the bottom" }), &json!({ "tab_id": 4 }));
        assert_eq!(scrolled, "scrolled the page down 500 px — at the bottom");
        // An action's return_state keeps the usual page-after rendering.
        let with_state = describe(
            "drag",
            &json!({
                "text": "dragged index 3 onto index 7",
                "readiness": { "status": "met", "condition": "visible_text", "text": "Moved", "elapsedMs": 40 },
                "snapshot": { "url": "https://a.test", "title": "A", "elements": [], "total": 0 }
            }),
            &json!({ "tab_id": 4 }),
        );
        assert!(with_state.starts_with("dragged index 3 onto index 7\n\n"), "{with_state}");
        assert!(with_state.contains("readiness: met (visible_text, 40 ms) text=\"Moved\""), "{with_state}");
        assert!(with_state.contains("page after the action"), "{with_state}");
        // Navigation by history prints what the extension says happened.
        let back = describe("navigate", &json!({ "text": "went back in tab 2 to https://a.test/" }), &json!({ "tab_id": 2, "action": "back" }));
        assert_eq!(back, "went back in tab 2 to https://a.test/");
    }

    #[test]
    fn text_waits_and_evaluate_budgets_extend_the_call_timeout() {
        assert_eq!(call_timeout("snapshot", &json!({ "wait_for_text": "Done" }), false), CALL_TIMEOUT + Duration::from_secs(15));
        assert_eq!(call_timeout("snapshot", &json!({ "wait_for_text_gone": "Loading" }), false), CALL_TIMEOUT + Duration::from_secs(15));
        assert_eq!(call_timeout("snapshot", &json!({ "wait_for_text": null }), false), CALL_TIMEOUT);
        assert_eq!(call_timeout("evaluate", &json!({}), false), CALL_TIMEOUT + Duration::from_secs(5));
        assert_eq!(call_timeout("evaluate", &json!({ "timeout_ms": 60000 }), false), CALL_TIMEOUT + Duration::from_secs(10));
        assert!(super::safe_to_repeat("console") && super::safe_to_repeat("network"));
        assert!(!super::safe_to_repeat("evaluate") && !super::safe_to_repeat("scroll") && !super::safe_to_repeat("drag"));
    }

    #[test]
    fn downloads_wait_their_own_timeout_and_the_list_is_safe_to_repeat() {
        assert_eq!(call_timeout("download", &json!({}), false), Duration::from_secs(75));
        assert_eq!(call_timeout("download", &json!({ "timeout_ms": 1_000_000 }), false), Duration::from_secs(315));
        assert_eq!(call_timeout("download", &json!({ "timeout_ms": 2000 }), false), CALL_TIMEOUT);
        assert!(super::safe_to_repeat("list_downloads") && !super::safe_to_repeat("download"));
        let params = normalise("download", &json!({ "tab_id": 3, "index": 4, "filename": "a.pdf", "timeout_ms": 9000 }));
        assert_eq!(params["tabId"], json!(3));
        assert_eq!(params["filename"], json!("a.pdf"));
        assert_eq!(params["timeoutMs"], json!(9000));
        let text = describe("download", &json!({ "text": "downloaded a.pdf" }), &json!({}));
        assert_eq!(text, "downloaded a.pdf");
        assert_eq!(describe("list_downloads", &json!({ "text": "2 downloads" }), &json!({})), "2 downloads");
    }

    #[test]
    fn tab_commands_keep_index_in_normalise_for_bridge_resolution() {
        // `normalise` leaves index alone; `params_for` resolves it to tabId via list_tabs.
        let params = normalise("select_tab", &json!({ "index": 2 }));
        assert_eq!(params.get("index"), Some(&json!(2)));
        assert!(params.get("tabId").is_none());
        let params = normalise("close_tab", &json!({ "index": 1 }));
        assert!(params.get("tabId").is_none());
    }

    #[test]
    fn an_empty_tab_list_tells_the_model_what_to_do_next() {
        assert!(describe_tabs(&json!({ "tabs": [] })).contains("browser_open_tab"));
    }

    #[test]
    fn tab_lists_mark_the_active_tab() {
        let rendered = describe_tabs(&json!({
            "tabs": [
                { "tabId": 1, "title": "One", "url": "https://one", "active": false },
                { "tabId": 2, "title": "Two", "url": "https://two", "active": true }
            ]
        }));
        assert!(rendered.contains("  tab_id=1"), "{rendered}");
        assert!(rendered.contains("* tab_id=2"), "{rendered}");
    }

    #[test]
    fn the_whole_browser_view_says_which_tabs_can_be_taken_over() {
        let rendered = describe_tabs(&json!({
            "scope": "all",
            "tabs": [
                { "tabId": 1, "title": "Inbox", "url": "https://mail", "owned": false,
                  "adopted": false, "otherAgent": false, "attachable": true },
                { "tabId": 2, "title": "Docs", "url": "https://docs", "owned": true,
                  "adopted": false, "otherAgent": false, "attachable": true },
                { "tabId": 3, "title": "Checkout", "url": "https://shop", "owned": true,
                  "adopted": true, "otherAgent": false, "attachable": true },
                { "tabId": 4, "title": "Settings", "url": "chrome://settings", "owned": false,
                  "adopted": false, "otherAgent": false, "attachable": false },
                { "tabId": 5, "title": "Mail", "url": "https://mail2", "owned": false,
                  "adopted": false, "otherAgent": true, "sameSession": true, "attachable": true },
                { "tabId": 6, "title": "Bank", "url": "https://bank", "owned": false,
                  "adopted": false, "otherAgent": true, "sameSession": false, "attachable": true }
            ]
        }));
        assert!(rendered.contains("every Chrome tab (6 tabs)"), "{rendered}");
        assert!(rendered.contains("tab_id=5  Mail  [https://mail2]  (held by another server process with this session_id"), "{rendered}");
        assert!(rendered.contains("tab_id=6  Bank  [https://bank]  (another agent's tab)"), "{rendered}");
        assert!(rendered.contains("browser_use_tab to drive it"), "{rendered}");
        assert!(rendered.contains("(agent's own tab)"), "{rendered}");
        assert!(rendered.contains("agent is driving this"), "{rendered}");
        assert!(rendered.contains("cannot be automated"), "{rendered}");
    }

    #[test]
    fn the_agent_only_view_stays_free_of_ownership_tags() {
        let rendered = describe_tabs(&json!({
            "scope": "agent",
            "tabs": [{ "tabId": 1, "title": "One", "url": "https://one", "owned": true, "adopted": false }]
        }));
        assert!(rendered.starts_with("agent tab group"), "{rendered}");
        assert!(!rendered.contains("browser_use_tab"), "{rendered}");
    }

    // #93: a tab that vanished is explained by who closed it.
    #[test]
    fn tab_lists_name_recently_closed_agent_tabs_and_who_closed_them() {
        let rendered = describe_tabs(&json!({
            "scope": "agent",
            "tabs": [],
            "recentlyClosed": [
                { "tabId": 12, "title": "Quiz attempt", "url": "https://lms.example/quiz", "reason": "server_exit",
                  "description": "closed by the cleanup of MCP server pid 4242, which ran when that MCP server exited, 3m ago" },
                { "tabId": 13, "title": "", "url": "", "reason": "outside",
                  "description": "closed outside the agent (by the user, by the page itself, or by Chrome), 1m ago" }
            ]
        }));
        assert!(rendered.starts_with("the agent has no tabs open yet"), "{rendered}");
        assert!(rendered.contains("agent tabs closed in the last hour (newest first):"), "{rendered}");
        assert!(
            rendered.contains("  tab_id=12  Quiz attempt  [https://lms.example/quiz] — closed by the cleanup of MCP server pid 4242"),
            "{rendered}"
        );
        assert!(rendered.contains("  tab_id=13 — closed outside the agent"), "{rendered}");
        assert!(!describe_tabs(&json!({ "tabs": [] })).contains("closed in the last hour"));
    }

    #[test]
    fn releasing_a_tab_the_agent_opened_says_it_was_handed_off() {
        let args = json!({ "tab_id": 7 });
        let handed = describe("release_tab", &json!({ "released": 7, "handedOff": true }), &args);
        assert!(handed.starts_with("handed tab 7 to the user"), "{handed}");
        assert!(handed.contains("when this MCP server exits"), "{handed}");
        let adopted = describe("release_tab", &json!({ "released": 7, "handedOff": false }), &args);
        assert_eq!(adopted, "released tab 7 back to the user");
    }

    #[test]
    fn list_all_is_forwarded_to_the_extension() {
        let params = normalise("list_tabs", &json!({ "all": true }));
        assert_eq!(params["all"], json!(true));
    }

    #[test]
    fn taking_over_a_tab_warns_against_closing_it() {
        let rendered = describe(
            "use_tab",
            &json!({ "tabId": 9, "title": "Checkout", "url": "https://shop", "adopted": true }),
            &json!({ "tab_id": 9 }),
        );
        assert!(rendered.contains("now driving the user's tab 9"), "{rendered}");
        assert!(rendered.contains("browser_release_tab"), "{rendered}");
        assert!(rendered.contains("never browser_close_tab"), "{rendered}");
    }

    // #106: a restarted server takes its session's tabs back.
    #[test]
    fn taking_a_tab_back_from_an_earlier_server_says_whose_it_is_now() {
        let rendered = describe(
            "use_tab",
            &json!({ "tabId": 9, "title": "Checkout", "url": "https://shop", "adopted": true,
                     "takenBack": true, "from": "MCP server pid 1111, session_id \"s1\"" }),
            &json!({ "tab_id": 9 }),
        );
        assert!(rendered.contains("took tab 9 back from MCP server pid 1111"), "{rendered}");
        assert!(rendered.contains("never browser_close_tab"), "{rendered}");
        let rendered = describe(
            "use_tab",
            &json!({ "tabId": 9, "adopted": false, "takenBack": true, "from": "MCP server pid 1111" }),
            &json!({ "tab_id": 9 }),
        );
        assert!(rendered.contains("this server's own tab again"), "{rendered}");
    }

    #[test]
    fn re_taking_an_agent_tab_is_reported_as_a_no_op() {
        let rendered = describe("use_tab", &json!({ "tabId": 9, "adopted": false }), &json!({ "tab_id": 9 }));
        assert!(rendered.contains("already the agent's"), "{rendered}");
    }

    #[test]
    fn closing_a_taken_over_tab_reports_the_release_instead() {
        let rendered = describe("close_tab", &json!({ "released": 4 }), &json!({ "tab_id": 4 }));
        assert!(rendered.contains("released it instead of closing"), "{rendered}");
        // An agent-created tab still reads as a close.
        let rendered = describe("close_tab", &json!({ "closed": 4 }), &json!({ "tab_id": 4 }));
        assert_eq!(rendered, "closed tab 4");
    }

    #[test]
    fn cleanup_separates_closed_agent_tabs_from_returned_user_tabs() {
        let rendered = describe("close_all_tabs", &json!({ "closed": 2, "released": 1 }), &json!({}));
        assert!(rendered.contains("closed 2 agent tabs"), "{rendered}");
        assert!(rendered.contains("released 1 of the user's tab back to them"), "{rendered}");
        // Releasing only must not claim a group was removed.
        let rendered = describe("close_all_tabs", &json!({ "closed": 0, "released": 1 }), &json!({}));
        assert!(!rendered.contains("removed the tab group"), "{rendered}");
    }

    #[test]
    fn frames_the_extension_could_not_search_are_named() {
        let snapshot = describe("snapshot", &json!({ "title": "Profile", "elements": [], "total": 0, "frames": 2, "readiness": {
            "status": "timeout", "condition": "visible_selector", "selector": "[role=dialog]", "elapsedMs": 3000, "frames": 1 } }), &json!({}));
        assert!(snapshot.contains("note: 2 embedded frames on the page were not searched — controls inside them are not listed here; browser_screenshot shows the tab, frames included, without bringing it to front"), "{snapshot}");
        assert!(snapshot.contains("selector=[role=dialog] — not searched: 1 embedded frame;"), "{snapshot}");
        let plain = describe("snapshot", &json!({ "title": "Profile", "elements": [], "total": 0, "frames": 0 }), &json!({}));
        assert!(!plain.contains("embedded frame"), "{plain}");
    }

    #[test]
    fn elements_inside_frames_say_which_frame() {
        let snapshot = describe(
            "snapshot",
            &json!({ "title": "Support", "url": "https://support.example/", "total": 2, "frames": 1, "framesBlocked": 1, "framesSearched": 1,
                "elements": [
                    { "i": 0, "tag": "button", "label": "Contact", "inView": true },
                    { "i": 1, "tag": "button", "label": "Send", "frame": "Support Widget", "inView": true }
                ],
                "readiness": { "status": "met", "condition": "visible_selector", "selector": ".reply", "elapsedMs": 40, "frame": "Support Widget" } }),
            &json!({}),
        );
        assert!(snapshot.contains("  [0] button \"Contact\"\n"), "{snapshot}");
        assert!(snapshot.ends_with("  [1] button \"Send\" (in frame \"Support Widget\")"), "{snapshot}");
        assert!(snapshot.contains("selector=.reply in frame \"Support Widget\";"), "{snapshot}");
        assert!(snapshot.contains("1 embedded frame on the page was not searched (1 of them not allowed by the user's site rules)"), "{snapshot}");
        let read = describe("read", &json!({ "title": "Support", "url": "u", "text": "Hi\n\n[frame \"Support Widget\"]\nHello", "total": 34, "frames": 2 }), &json!({}));
        assert!(read.contains("[frame \"Support Widget\"]\nHello"), "{read}");
        assert!(read.contains("note: 2 embedded frames on the page could not be read"), "{read}");
    }

    #[test]
    fn a_browser_screenshot_says_how_to_click_what_it_shows() {
        let caption = describe_browser_screenshot(
            7,
            &json!({ "width": 700, "height": 450, "cssWidth": 1400, "cssHeight": 900, "mimeType": "image/jpeg" }),
        );
        assert_eq!(
            caption,
            "tab 7 as Chrome shows it, captured in the background: page 1400×900 CSS px; image 700×450 px (0.500 px per CSS px). \
             To click something seen at image pixel (px, py): browser_click x = px / 0.500, y = py / 0.500. \
             Prefer an index from browser_snapshot when the target is listed there."
        );
        let clipped = describe_browser_screenshot(
            7,
            &json!({ "width": 1000, "height": 4000, "cssWidth": 500, "cssHeight": 2000, "clip": { "x": 0, "y": -300.4 } }),
        );
        assert!(clipped.contains("500×2000 CSS px starting at viewport point (0, -300)"), "{clipped}");
        assert!(clipped.contains("image 1000×4000 px (2.000 px per CSS px)"), "{clipped}");
        assert!(clipped.contains("browser_click x = 0 + px / 2.000, y = -300 + py / 2.000"), "{clipped}");
        assert!(clipped.contains("needs browser_scroll first"), "{clipped}");
        let old = describe_browser_screenshot(7, &json!({ "data": "aGk=" }));
        assert!(old.contains("older than this server"), "{old}");
    }

    #[test]
    fn screenshot_options_reach_the_extension_under_its_names() {
        let params = normalise("screenshot", &json!({ "tab_id": 3, "format": "jpeg", "quality": 70, "max_width": 800, "session_id": "s" }));
        assert_eq!(params, json!({ "tabId": 3, "format": "jpeg", "quality": 70, "maxWidth": 800, "sessionId": "s" }));
    }

    #[test]
    fn snapshot_pagination_is_forwarded_and_described() {
        let params = normalise("snapshot", &json!({"tab_id": 7, "offset": 250, "limit": 20}));
        assert_eq!(params["offset"], 250);
        assert_eq!(params["limit"], 20);
        let result = json!({
            "title": "Many controls", "url": "https://example.com/", "scope": "modal", "dialog": "Share Recording",
            "offset": 250, "limit": 20, "total": 300, "truncated": true, "nextOffset": 270,
            "elements": [{"i": 250, "tag": "button", "label": "Next", "inView": true}]
        });
        let text = describe_snapshot(&result);
        assert!(text.contains("scope: modal; offset=250, limit=20, total=300"));
        // #71: the dialog the snapshot is scoped to is named.
        assert!(text.contains("dialog: \"Share Recording\" — only its controls are listed"), "{text}");
        assert!(text.contains("truncated — continue with browser_snapshot offset=270, limit=20"));
        assert!(text.contains("[250] button \"Next\""));
        let last = describe_snapshot(&json!({"total": 300, "offset": 300, "truncated": false}));
        // An extension older than the server answers without readiness/total.
        assert!(super::describe_readiness(&json!({ "elements": [] })).contains("older than this server"));
        assert!(super::describe_readiness(&json!({ "snapshot": {} })).contains("older than this server"));
        assert_eq!(super::describe_readiness(&json!({ "elements": [], "total": 0 })), "");
        assert!(!last.contains("continue with"));
    }

    #[test]
    fn closing_nothing_is_reported_as_nothing() {
        let no_args = json!({});
        assert!(describe("close_all_tabs", &json!({ "closed": 0 }), &no_args).contains("nothing to clean up"));
        assert!(describe("close_all_tabs", &json!({ "closed": 1 }), &no_args).contains("closed 1 agent tab "));
        assert!(describe("close_all_tabs", &json!({ "closed": 3 }), &no_args).contains("closed 3 agent tabs"));
    }

    #[test]
    fn a_freshly_opened_tab_echoes_the_requested_url() {
        // Chrome answers before the tab loads, so title and url come back empty;
        // rendering that verbatim reads like the open failed.
        let rendered = describe(
            "open_tab",
            &json!({ "tabId": 42 }),
            &json!({ "url": "https://example.com" }),
        );
        assert!(rendered.contains("https://example.com"), "{rendered}");
        assert!(rendered.contains("tab_id=42"), "{rendered}");
        assert!(!rendered.contains("[]"), "empty url pair leaked: {rendered}");
    }

    #[test]
    fn fill_and_key_presses_say_what_the_field_holds_and_what_was_sent() {
        let args = json!({ "tab_id": 9, "index": 4, "text": "New words" });
        assert_eq!(
            describe("fill", &json!({ "target": "[4] textarea \"About\"", "matches": true }), &args),
            "filled [4] textarea \"About\" in tab 9 with 9 characters, replacing its value"
        );
        let limited = describe(
            "fill",
            &json!({ "target": "[4] input", "matches": false, "actualLength": 3, "value": "New" }),
            &args,
        );
        assert!(limited.contains("but the field now holds 3 characters that differ from the text: \"New\""), "{limited}");
        assert_eq!(
            describe("fill", &json!({ "target": "[4] input", "matches": true }), &json!({ "tab_id": 9, "text": "" })),
            "cleared [4] input in tab 9"
        );
        let pressed = describe(
            "press",
            &json!({ "pressed": "Ctrl+A", "focused": "[4] textarea", "selected": 1612, "note": "sent Cmd+A as Ctrl+A" }),
            &json!({ "tab_id": 9, "key": "a", "modifiers": ["cmd"] }),
        );
        assert_eq!(
            pressed,
            "pressed Ctrl+A in tab 9 — focus is now on [4] textarea with 1612 characters selected — sent Cmd+A as Ctrl+A"
        );
        let params = normalise("press", &json!({ "tab_id": 9, "key": "a", "modifiers": ["cmd"] }));
        assert_eq!(params["modifiers"], json!(["cmd"]));
    }

    #[test]
    fn checkbox_state_shows_in_snapshots_and_after_a_click() {
        let snapshot = describe_snapshot(&json!({
            "title": "Users", "url": "https://play.example/users",
            "elements": [
                { "i": 3, "tag": "input[checkbox]", "label": "Admin (all permissions)", "state": "unchecked", "inView": true },
                { "i": 10, "tag": "input[checkbox]", "label": "Release apps", "state": "checked, disabled", "inView": false }
            ]
        }));
        assert!(snapshot.contains("[3] input[checkbox] \"Admin (all permissions)\" (unchecked)"), "{snapshot}");
        assert!(snapshot.contains("[10] input[checkbox] \"Release apps\" (checked, disabled)  (scrolled out of view)"), "{snapshot}");
        let clicked = describe(
            "click",
            &json!({ "route": "input", "target": "[10] input[checkbox] \"Release apps\"", "state": "checked" }),
            &json!({ "tab_id": 9, "index": 10 }),
        );
        assert_eq!(clicked, "clicked in tab 9 — [10] input[checkbox] \"Release apps\", with real mouse input — it is now checked");
    }

    #[test]
    fn action_confirmations_name_the_tab_they_acted_on() {
        // "click ok" tells a model nothing; these mirror the macOS wording.
        let tab = json!({ "tab_id": 9 });
        assert!(describe("select_tab", &json!({}), &tab).starts_with("asked Chrome to select tab 9"));
        assert_eq!(
            describe("select_tab", &json!({ "tabId": 9, "activated": true }), &tab),
            "tab 9 is reported active by Chrome; page rendering is not verified"
        );
        let background = describe("select_tab", &json!({ "tabId": 9, "activated": false }), &tab);
        assert!(background.starts_with("tab 9 was NOT brought to front"), "{background}");
        assert!(background.contains("bring_to_front=true interrupts them"), "{background}");
        assert!(background.contains("browser_screenshot"), "{background}");
        assert_eq!(
            describe("select_tab", &json!({ "tabId": 9, "activated": true, "windowFocused": true }), &tab),
            "tab 9 is reported active by Chrome and its window was brought to front; page rendering is not verified"
        );
        assert_eq!(describe("close_tab", &json!({}), &tab), "closed tab 9");
        assert_eq!(
            describe("press", &json!({}), &json!({ "tab_id": 9, "key": "Enter" })),
            "pressed Enter in tab 9"
        );
        assert_eq!(
            describe(
                "press",
                &json!({ "pressed": "Tab", "focused": "[7] input \"Privacy policy\"" }),
                &json!({ "tab_id": 9, "key": "Tab" })
            ),
            "pressed Tab in tab 9 — focus is now on [7] input \"Privacy policy\""
        );
        assert_eq!(
            describe("type", &json!({}), &json!({ "tab_id": 9, "text": "hello" })),
            "typed 5 characters into tab 9"
        );
        assert_eq!(
            describe("navigate", &json!({}), &json!({ "tab_id": 9, "url": "https://a.test" })),
            "navigated tab 9 to https://a.test"
        );
    }

    #[test]
    fn a_loaded_tab_reports_its_own_title() {
        let rendered = describe(
            "open_tab",
            &json!({ "tabId": 7, "title": "Example Domain", "url": "https://example.com/" }),
            &json!({}),
        );
        assert!(rendered.contains("Example Domain"), "{rendered}");
    }

    #[test]
    fn upload_paths_are_checked_on_this_computer_before_anything_is_sent() {
        let dir = std::env::temp_dir().join(format!("cu-upload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("resume.pdf");
        std::fs::write(&file, b"%PDF-1.4").expect("temp file");
        let file = file.to_string_lossy().into_owned();
        let missing = dir.join("missing.pdf").to_string_lossy().into_owned();
        let folder = dir.to_string_lossy().into_owned();
        let check = |paths: serde_json::Value| check_upload_paths(&json!({ "tab_id": 1, "index": 2, "paths": paths }));

        assert_eq!(check(json!([file.clone()])), Ok(()));
        assert_eq!(check(json!([file.clone(), file.clone()])), Ok(()));
        let error = check(json!([file.clone(), missing.clone()])).unwrap_err();
        assert!(error.starts_with(&format!("not attached: {missing} does not exist on this computer")), "{error}");
        assert!(error.contains("on the computer running Chrome and this server"), "{error}");
        assert!(check(json!([folder])).unwrap_err().contains("is a folder, not a file"));
        assert!(check(json!(["resume.pdf"])).unwrap_err().contains("is not an absolute path"));
        assert!(check(json!([])).unwrap_err().starts_with("paths must list 1 to 50"));
        assert!(check(json!(vec![file.clone(); 51])).unwrap_err().starts_with("paths must list 1 to 50"));
        assert!(check(json!([""])).unwrap_err().starts_with("paths[0] must be a nonempty string"));
        assert!(check(json!([7])).unwrap_err().starts_with("paths[0] must be a nonempty string"));
        assert!(check_upload_paths(&json!({ "tab_id": 1, "index": 2 })).unwrap_err().contains("missing required argument 'paths'"));

        // The check runs before the bridge is consulted: a missing file is
        // reported as missing even with no Chrome connected.
        let mut bridge = BrowserBridge::inert();
        let error = bridge
            .call("upload_file", &json!({ "tab_id": 1, "index": 2, "paths": [missing.clone()] }))
            .unwrap_err();
        assert!(error.contains("does not exist on this computer"), "{error}");
        // The paths travel to the extension as given.
        let params = normalise("upload_file", &json!({ "tab_id": 1, "index": 2, "paths": [file.clone()] }));
        assert_eq!(params["paths"], json!([file]));
        assert_eq!(params["index"], json!(2));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn upload_says_what_the_input_holds_and_that_nothing_was_submitted() {
        let args = json!({ "tab_id": 9, "index": 4, "paths": ["/tmp/a.txt", "/tmp/b.png"] });
        let text = describe(
            "upload_file",
            &json!({ "attached": true, "target": "[4] input[file] \"Attachments\"", "files": ["a.txt", "b.png"], "count": 2,
                     "received": ["a.txt", "b.png"], "taken": null, "events": { "input": true, "change": true } }),
            &args,
        );
        assert!(
            text.starts_with("attached 2 files to [4] input[file] \"Attachments\" in tab 9: a.txt, b.png — the page got its change event."),
            "{text}"
        );
        assert!(text.contains("No form was submitted"), "{text}");
        assert!(text.contains("may already be sending them"), "{text}");
        let quiet = describe(
            "upload_file",
            &json!({ "target": "[4] input[file]", "files": ["a.txt"], "events": { "input": false, "change": false } }),
            &args,
        );
        assert!(quiet.starts_with("attached 1 file to [4] input[file] in tab 9: a.txt — but 2 were sent"), "{quiet}");
        assert!(quiet.contains("the page got no change event"), "{quiet}");
        assert!(quiet.contains("only staged in the input"), "{quiet}");
        // return_state appends the page after the action, like every action.
        let with_state = describe(
            "upload_file",
            &json!({ "target": "[4] input[file]", "files": ["a.txt", "b.png"], "events": { "change": true },
                     "readiness": { "status": "not_requested", "condition": "document_load", "elapsedMs": 400 },
                     "snapshot": { "title": "Upload", "url": "https://a.example/", "elements": [], "total": 0 } }),
            &args,
        );
        assert!(with_state.contains("page after the action"), "{with_state}");
    }

    #[test]
    fn upload_to_a_page_that_takes_the_files_at_once_is_not_reported_as_failed() {
        // #89: GitHub's comment box reads the files in its change handler,
        // starts uploading them and empties the input.
        let args = json!({ "tab_id": 9, "index": 4, "paths": ["C:\\a.png", "C:\\b.png"] });
        let cleared = describe(
            "upload_file",
            &json!({ "target": "[4] input[file]", "files": [], "count": 0, "received": ["a.png", "b.png"], "taken": "cleared",
                     "events": { "input": true, "change": true } }),
            &args,
        );
        assert!(
            cleared.starts_with("attached 2 files to [4] input[file] in tab 9: a.png, b.png — the page took them in its change event and then emptied the input"),
            "{cleared}"
        );
        assert!(!cleared.contains("were sent"), "{cleared}");
        assert!(cleared.contains("upload has most likely started"), "{cleared}");
        assert!(cleared.contains("Do not attach them again"), "{cleared}");
        let replaced = describe(
            "upload_file",
            &json!({ "target": "[4] input[file]", "files": [], "received": ["a.png", "b.png"], "taken": "replaced",
                     "events": { "change": true } }),
            &args,
        );
        assert!(replaced.contains("then replaced the input with a new one"), "{replaced}");
        // An extension too old to report what the page received keeps the
        // plain count.
        let old = describe(
            "upload_file",
            &json!({ "target": "[4] input[file]", "files": [], "events": { "change": true } }),
            &args,
        );
        assert!(old.starts_with("attached 0 files to [4] input[file] in tab 9 — but 2 were sent"), "{old}");
    }

    #[test]
    fn dialog_arguments_reach_the_extension_under_its_names() {
        let params = normalise(
            "handle_dialog",
            &json!({ "tab_id": 4, "action": "accept", "prompt_text": "Hardware", "dialog_id": "d3", "session_id": "t1" }),
        );
        assert_eq!(params, json!({ "tabId": 4, "action": "accept", "promptText": "Hardware", "dialogId": "d3", "sessionId": "t1" }));
    }

    #[test]
    fn a_snapshot_of_a_paused_page_names_the_dialog_first() {
        let dialog = json!({ "id": "d3", "type": "prompt", "message": "Name the list", "defaultPrompt": "Groceries" });
        let snapshot = json!({ "title": "Lists", "url": "https://l.example/", "elements": [], "total": 0, "jsDialog": dialog,
            "empty": "nothing is listed while the page waits on its JavaScript prompt dialog (d3); answer it with browser_handle_dialog" });
        let text = describe("snapshot", &snapshot, &json!({ "tab_id": 2 }));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Lists  [https://l.example/]");
        assert_eq!(
            lines[1],
            "dialog open: JavaScript prompt dialog d3: \"Name the list\" (default text \"Groceries\") — the page is paused until browser_handle_dialog answers it (dialog_id=d3)"
        );
        assert!(text.contains("note: nothing is listed while the page waits"), "{text}");
        // The page after an action shows it the same way.
        let after = describe(
            "click",
            &json!({ "snapshot": snapshot, "readiness": { "status": "not_requested", "condition": "document_load", "elapsedMs": 1 } }),
            &json!({ "tab_id": 2 }),
        );
        assert!(after.contains("dialog open: JavaScript prompt dialog d3"), "{after}");
    }

    #[test]
    fn an_action_that_opened_a_dialog_says_so() {
        let note = "the page opened a JavaScript alert dialog d4: \"Saved\" and is paused until it is answered: call browser_handle_dialog with dialog_id=d4 to accept or dismiss it";
        for command in ["click", "press", "type", "navigate"] {
            let text = describe(
                command,
                &json!({ "jsDialog": { "id": "d4", "type": "alert", "message": "Saved" }, "note": note, "pressed": "Enter" }),
                &json!({ "tab_id": 6, "text": "hi", "url": "https://a.test", "key": "Enter" }),
            );
            assert!(text.ends_with(&format!(" — {note}")), "{command}: {text}");
        }
    }

    #[test]
    fn an_answered_dialog_says_what_was_answered_and_what_came_next() {
        let accepted = describe(
            "handle_dialog",
            &json!({ "tabId": 5, "action": "accept", "dialog": { "id": "d3", "type": "prompt", "message": "Name the list", "defaultPrompt": "" }, "promptChars": 8 }),
            &json!({}),
        );
        assert_eq!(
            accepted,
            "accepted the dialog in tab 5 — JavaScript prompt dialog d3: \"Name the list\", entering 8 characters. The page runs again; browser_snapshot to see it"
        );
        let chained = describe(
            "handle_dialog",
            &json!({ "tabId": 5, "action": "dismiss", "dialog": { "id": "d5", "type": "confirm", "message": "Delete?" }, "next": { "id": "d6", "type": "alert", "message": "Kept" } }),
            &json!({}),
        );
        assert_eq!(
            chained,
            "dismissed the dialog in tab 5 — JavaScript confirm dialog d5: \"Delete?\". The page opened another at once: JavaScript alert dialog d6: \"Kept\" — it is paused until browser_handle_dialog answers that one too (dialog_id=d6)"
        );
        let kept = describe(
            "handle_dialog",
            &json!({ "tabId": 5, "action": "accept", "dialog": { "id": "d7", "type": "prompt", "message": "Name", "defaultPrompt": "List" }, "promptDefault": true }),
            &json!({}),
        );
        assert!(kept.contains("(default text \"List\"), keeping its default text."), "{kept}");
    }

    #[test]
    fn page_errors_list_each_problem_and_when_watching_began() {
        let text = describe(
            "page_errors",
            &json!({ "tabId": 8, "since": "4m", "limit": 50, "dropped": 2, "entries": [
                { "kind": "request", "ago": "5m", "text": "HTTP 404 Not Found", "url": "https://s.example/old.png", "earlier": true },
                { "kind": "console.error", "ago": "5m", "text": "boot failed" },
                { "kind": "exception", "ago": "12s", "text": "Uncaught TypeError: x is null", "url": "https://s.example/app.js:12:5" },
                { "kind": "request", "ago": "11s", "text": "HTTP 500 Internal Server Error", "url": "https://api.example/orders", "repeats": 3 }
            ] }),
            &json!({ "tab_id": 8 }),
        );
        assert_eq!(
            text,
            [
                "4 problems in tab 8: exceptions and console errors the page has logged since it loaded (Chrome keeps a limited number), and failed requests since the agent attached 4m ago (2 older ones dropped; the latest 50 are kept). URLs are shown without query strings or fragments:",
                "  request 5m ago (before the agent attached): HTTP 404 Not Found  [https://s.example/old.png]",
                "  console.error 5m ago: boot failed",
                "  exception 12s ago: Uncaught TypeError: x is null  [https://s.example/app.js:12:5]",
                "  request 11s ago: HTTP 500 Internal Server Error  [https://api.example/orders] (repeated 3 times)",
            ]
            .join("\n")
        );
    }

    #[test]
    fn a_clean_page_says_so_and_a_fresh_capture_says_it_just_began() {
        let clean = describe("page_errors", &json!({ "tabId": 8, "since": "2m", "limit": 50, "dropped": 0, "entries": [] }), &json!({}));
        assert_eq!(
            clean,
            "no problems in tab 8: no uncaught exceptions or console errors logged since the page loaded, and no failed requests since the agent attached 2m ago"
        );
        let fresh = describe(
            "page_errors",
            &json!({ "tabId": 8, "since": "0s", "fresh": true, "limit": 50, "dropped": 0, "entries": [] }),
            &json!({}),
        );
        assert!(fresh.contains("and no failed requests since the agent began watching it just now"), "{fresh}");
        assert!(fresh.ends_with("repeat what went wrong, then call browser_page_errors again"), "{fresh}");
    }

    #[test]
    fn page_errors_say_why_exceptions_could_not_be_read() {
        let note = "exceptions and console errors cannot be read while the page waits on JavaScript dialog d2";
        let empty = describe("page_errors", &json!({ "tabId": 8, "since": "1m", "note": note, "entries": [] }), &json!({}));
        assert_eq!(empty, format!("no failed requests since the agent attached 1m ago in tab 8\nnote: {note}"));
        let listed = describe(
            "page_errors",
            &json!({ "tabId": 8, "since": "1m", "note": note, "entries": [{ "kind": "request", "ago": "3s", "text": "HTTP 403 Forbidden" }] }),
            &json!({}),
        );
        assert!(listed.ends_with(&format!("  request 3s ago: HTTP 403 Forbidden\nnote: {note}")), "{listed}");
    }
}
