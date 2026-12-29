// MT Code desktop control — Chrome side.
//
// The agent works in tabs it owns. Ownership is acquired two ways:
//
//   - `open_tab` creates a new background tab and collects it into a labelled
//     tab group. The user's own tabs are untouched and they keep browsing.
//   - `use_tab` adopts a tab the user already had open, on request, so the
//     agent can drive a page that is already signed in / mid-flow rather than
//     re-opening it. An adopted tab is never moved into the group and never
//     closed on cleanup — releasing it just hands it back.
//
// Page interaction goes through the DevTools protocol rather than synthetic
// mouse input, which is what makes it work in a *background* tab: a window only
// renders its active tab, so anything coordinate-based would be blind the
// moment the user switches away.
//
// Commands arrive from the desktop app over native messaging; every reply
// carries the originating request id.

// Embedder configuration. `scripts/build-extension.mjs` rewrites the block
// between the markers to build a variant for an app that runs the server under
// its own identity (its own native-messaging host name, its own group title).
// @embed-config-begin
/**
 * Native-messaging hosts to connect to — every one of them, at the same time.
 * Each host is a separate desktop bridge: `com.munim.mtcode.desktop` is the one
 * MT Code registers for the server it bundles, and
 * `com.munimtech.computer_use.desktop` is the standalone server's (npx, a
 * checkout, another MCP client). Connecting to only the first that answered
 * left whichever server did not own that host without a browser. A host with no
 * manifest on this machine simply stays disconnected.
 */
const NATIVE_HOSTS = ["com.munim.mtcode.desktop", "com.munimtech.computer_use.desktop"];
/** Title of the agent's tab group. */
const GROUP_TITLE = "MT Code";
// @embed-config-end
/**
 * Chrome's tab-group palette. Two MCP clients sharing one window are told apart
 * by colour, not by an id in the group title: the strip is narrow, and a hash
 * next to the product name reads as noise rather than as information.
 */
const GROUP_COLORS = ["blue", "cyan", "purple", "pink", "green", "yellow", "orange", "red", "grey"];
const OWNED_STATE_KEY = "ownedState";

/**
 * Per-MCP-client ownership. Cursor and MT Code (and extra MCP children) share
 * one extension via the desktop bridge; each process has its own clientId so
 * one client's cleanup cannot close another client's tabs.
 *
 * `tabs` is every owned tab; `adopted` is the subset that was the user's. The
 * favicon an adopted tab had before it was badged is kept in the page itself
 * (see applyFavicon), so a release can put the tab back the way we found it.
 *
 * @typedef {{ tabs: Set<number>, adopted: Set<number>, groupId: number|null }} ClientOwned
 * @type {Map<string, ClientOwned>}
 */
const clients = new Map();
/** tabId → clientId, for assertOwned / favicon listeners / onRemoved. */
const tabOwner = new Map();
/** Tabs we have attached the debugger to, so we detach exactly once. */
const attached = new Set();
/**
 * One native-messaging connection per host in NATIVE_HOSTS. Commands are
 * answered on the port they arrived on, so two bridges never see each other's
 * replies. Tab ownership is keyed by the MCP process's client id, not by the
 * port, so a bridge that reconnects (or re-elects its owner) keeps its tabs.
 *
 * @typedef {{ port: any, reconnectTimer: any, quickRetries: number }} HostLink
 * @type {Map<string, HostLink>}
 */
const hostLinks = new Map(NATIVE_HOSTS.map((host) => [host, { port: null, reconnectTimer: null, quickRetries: 0 }]));
/** Quick retries since the last message; the minute alarm takes over after. */
const QUICK_RETRY_LIMIT = 5;
let stateReady = null;

function requireClientId(params) {
  const clientId = params && typeof params.clientId === "string" ? params.clientId.trim() : "";
  if (!clientId) throw new Error("clientId is required");
  return clientId;
}

/** @returns {ClientOwned} */
function clientState(clientId) {
  let state = clients.get(clientId);
  if (!state) {
    state = { tabs: new Set(), adopted: new Set(), groupId: null };
    clients.set(clientId, state);
  }
  return state;
}

function groupColorFor(clientId) {
  // Stable per client, so a reconnecting agent lands back on its own colour
  // rather than repainting the group the user has been watching.
  let hash = 0;
  for (let i = 0; i < clientId.length; i++) hash = (hash * 31 + clientId.charCodeAt(i)) >>> 0;
  return GROUP_COLORS[hash % GROUP_COLORS.length];
}

async function persistOwnedState() {
  try {
    const serialized = {};
    for (const [clientId, state] of clients) {
      serialized[clientId] = {
        tabs: Array.from(state.tabs),
        adopted: Array.from(state.adopted),
        groupId: state.groupId,
        processId: state.processId,
        sessionId: state.sessionId,
      };
    }
    await chrome.storage.session.set({ [OWNED_STATE_KEY]: { clients: serialized } });
  } catch {
    // Storage can fail in restricted contexts; ownership still works in-memory.
  }
}

async function restoreOwnedState() {
  try {
    const stored = await chrome.storage.session.get(OWNED_STATE_KEY);
    const state = stored?.[OWNED_STATE_KEY];
    if (!state || typeof state !== "object") return;

    clients.clear();
    tabOwner.clear();

    const serialized = state.clients && typeof state.clients === "object" ? state.clients : {};
    for (const [clientId, entry] of Object.entries(serialized)) {
      if (!entry || typeof entry !== "object") continue;
      const next = clientState(clientId);
      next.processId = typeof entry.processId === "string" ? entry.processId : clientId;
      next.sessionId = typeof entry.sessionId === "string" ? entry.sessionId : null;
      for (const tabId of Array.isArray(entry.tabs) ? entry.tabs : []) {
        if (typeof tabId !== "number") continue;
        try {
          await chrome.tabs.get(tabId);
          next.tabs.add(tabId);
          tabOwner.set(tabId, clientId);
        } catch {
          // Tab closed while the service worker was asleep.
        }
      }
      for (const tabId of Array.isArray(entry.adopted) ? entry.adopted : []) {
        // Only tabs that survived the ownership restore above can stay adopted.
        if (next.tabs.has(tabId)) next.adopted.add(tabId);
      }
      next.groupId = typeof entry.groupId === "number" ? entry.groupId : null;
      if (next.groupId !== null) {
        try {
          await chrome.tabGroups.get(next.groupId);
        } catch {
          next.groupId = null;
        }
      }
    }
    await persistOwnedState();
  } catch {
    // Fresh start if session storage is unavailable.
  }
}

function ensureStateReady() {
  if (!stateReady) stateReady = restoreOwnedState().then(restoreClosedLog);
  return stateReady;
}

// ── closure provenance (#93) ────────────────────────────────────────────────
//
// An agent tab can go away in four ways: browser_close_tab, close_all_tabs,
// the cleanup its MCP server runs when it exits or loses the bridge, or
// something outside the agent (the user, the page, Chrome). Each closure of
// an agent tab is logged with who closed it and why, so a tab that vanished
// between turns is explained instead of guessed at. The log lives in session
// storage, like ownership, so it survives the service worker sleeping.

const CLOSED_LOG_KEY = "closedTabs";
const CLOSED_LOG_LIMIT = 50;
/** list_tabs shows closures from this long ago at most. */
const CLOSED_SHOWN_MS = 60 * 60_000;
/**
 * @typedef {{ tabId: number, title: string, url: string, at: number, reason: string,
 *   processId: string|null, sessionId: string|null }} ClosedTab
 * @type {ClosedTab[]}
 */
let closedLog = [];

async function restoreClosedLog() {
  try {
    const stored = await chrome.storage.session.get(CLOSED_LOG_KEY);
    const entries = stored?.[CLOSED_LOG_KEY];
    if (Array.isArray(entries)) closedLog = entries.filter((entry) => typeof entry?.tabId === "number");
  } catch {
    // No storage: the log starts empty.
  }
}

/// Log that one of a client's tabs is being closed, and why. Called before
/// the tab is removed, while its title and address can still be read.
async function noteClosed(clientId, tabId, reason, tab = null) {
  const state = clients.get(clientId);
  let info = tab;
  if (!info) info = await chrome.tabs.get(tabId).catch(() => null);
  closedLog.push({
    tabId,
    title: String(info?.title || "").slice(0, 80),
    url: String(info?.url || "").slice(0, 200),
    at: Date.now(),
    reason,
    processId: state?.processId ?? clientId,
    sessionId: state?.sessionId ?? null,
  });
  if (closedLog.length > CLOSED_LOG_LIMIT) closedLog = closedLog.slice(-CLOSED_LOG_LIMIT);
  try {
    await chrome.storage.session.set({ [CLOSED_LOG_KEY]: closedLog });
  } catch {
    // The log still holds it in memory.
  }
}

/// `MCP server pid 4242, session_id "s1"`: the process id the servers send is
/// `mcp-<nanos>-<pid>`, and an embedder's own id is named as it is.
function closerName(entry) {
  const pid = /^mcp-\d+-(\d+)$/.exec(String(entry.processId || ""))?.[1];
  const server = pid ? `MCP server pid ${pid}` : `MCP client ${entry.processId || "unknown"}`;
  return entry.sessionId ? `${server}, session_id "${entry.sessionId}"` : server;
}

function closedAgo(at) {
  const seconds = Math.max(0, Math.round((Date.now() - at) / 1000));
  if (seconds < 90) return `${seconds}s`;
  if (seconds < 5400) return `${Math.round(seconds / 60)}m`;
  return `${Math.round(seconds / 3600)}h`;
}

/// How one logged closure happened, in words.
function describeClosed(entry) {
  const who = closerName(entry);
  const how = {
    close_tab: `closed by browser_close_tab from ${who}`,
    close_all_tabs: `closed by browser_close_all_tabs from ${who}`,
    server_exit: `closed by the cleanup of ${who}, which ran when that MCP server exited or lost its link to ` +
      "the browser bridge: a server's cleanup closes every tab it opened that was not handed to the user with " +
      "browser_release_tab",
    outside: `closed outside the agent (by the user, by the page itself, or by Chrome) while ${who} owned it`,
  }[entry.reason] ?? `closed (${entry.reason}) while ${who} owned it`;
  return `${how}, ${closedAgo(entry.at)} ago`;
}

/// Why a tab id names none of this agent's tabs: held under this task's
/// session_id by another server process, or the closure, when one was logged.
function notOwnedError(tabId, clientId = undefined) {
  const twin = clientId === undefined ? null : sameSessionHolder(clientId, tabId);
  if (twin) {
    return new Error(
      `tab ${tabId} is not one of this agent's tabs — it is held by ${closerName(twin.state)}, another MCP ` +
        "server process with this same session_id (a server was restarted, or a call to it was interrupted and " +
        `a new server started). browser_use_tab with tab_id ${tabId} takes it over for this server`,
    );
  }
  const entry = closedLog.findLast((logged) => logged.tabId === tabId);
  const why = entry ? ` — it was ${describeClosed(entry)}` : "";
  return new Error(`tab ${tabId} is not one of this agent's tabs${why}`);
}

/// The client holding a tab for the same task in another MCP server process:
/// same session_id, another process id. An MCP server that is restarted (an
/// interrupted tool call, a harness reload) comes back with a new process id
/// and the same session_id, and its tabs are still held under the old id,
/// which may never send anything again (#106). Without a session_id there is
/// nothing to tell the task by, so only explicit sessions match.
function sameSessionHolder(clientId, tabId) {
  const holder = tabOwner.get(tabId);
  if (holder === undefined || holder === clientId) return null;
  const mine = clients.get(clientId);
  const theirs = clients.get(holder);
  if (!mine?.sessionId || !theirs?.sessionId || theirs.sessionId !== mine.sessionId) return null;
  if ((theirs.processId ?? holder) === (mine.processId ?? clientId)) return null;
  return { holder, state: theirs };
}

/// The most recent closures, newest first, as list_tabs reports them.
function recentClosures() {
  const since = Date.now() - CLOSED_SHOWN_MS;
  return closedLog
    .filter((entry) => entry.at >= since)
    .slice(-10)
    .reverse()
    .map((entry) => ({
      tabId: entry.tabId,
      title: entry.title,
      url: entry.url,
      reason: entry.reason,
      description: describeClosed(entry),
    }));
}

// ── native messaging ────────────────────────────────────────────────────────

/** Connect every configured host that is not connected already. */
function connect() {
  for (const host of NATIVE_HOSTS) connectHost(host);
}

function connectHost(host) {
  const link = hostLinks.get(host);
  if (!link || link.port) return;
  let sessionPort;
  try {
    sessionPort = chrome.runtime.connectNative(host);
  } catch {
    // Chrome throws for a malformed host name; nothing to retry.
    return;
  }
  link.port = sessionPort;
  sessionPort.onMessage.addListener((msg) => {
    link.quickRetries = 0;
    void handleCommand(msg, sessionPort);
  });
  sessionPort.onDisconnect.addListener(() => {
    const error = chrome.runtime.lastError;
    if (link.port !== sessionPort) return;
    link.port = null;
    // No manifest for this host (that server is not installed here) or it is
    // not allowed for this extension: retrying in seconds cannot help, so
    // leave it to the minute alarm, which also notices a later install.
    if (/not found|forbidden|invalid/i.test(String(error?.message ?? ""))) return;
    // Losing the transport is not the end of every task. In particular, an
    // owning MCP process can exit while peers elect a replacement. Keep their
    // tabs and ownership; only explicit client/session cleanup may close them.
    // Retry quickly so a re-elected owner is picked up within seconds, but back
    // off: with no MCP server running every attempt spawns a native host.
    if (link.reconnectTimer === null && link.quickRetries < QUICK_RETRY_LIMIT) {
      const delay = 1000 * 2 ** link.quickRetries;
      link.quickRetries += 1;
      link.reconnectTimer = setTimeout(() => {
        link.reconnectTimer = null;
        connectHost(host);
      }, delay);
    }
  });
}

// The desktop app comes and goes with the user's session, so reconnect on a
// schedule. An alarm rather than setTimeout: a service worker is terminated
// when idle and timers do not survive that, which would strand the connection
// until the user reloaded the extension by hand.
// Chrome clamps alarm periods to a minute, so ask for what we will get.
chrome.alarms.create("cu-reconnect", { periodInMinutes: 1 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === "cu-reconnect") connect();
});
chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
// Connect as soon as the service worker evaluates. onStartup/onInstalled alone
// can miss unpacked loads; content-script pings also wake us via onMessage.
chrome.runtime.onMessage.addListener((msg) => {
  if (msg && msg.type === "cu-wake") connect();
});
connect();

function reply(portRef, id, result) {
  try {
    portRef?.postMessage({ id, ok: true, result });
  } catch {
    // Port went away mid-command; drop the reply.
  }
}

function replyError(portRef, id, message) {
  try {
    portRef?.postMessage({ id, ok: false, error: String(message) });
  } catch {
    // Port went away mid-command; drop the reply.
  }
}

// ── tab + group management ──────────────────────────────────────────────────

// Commands for one task run in order. Different tasks never share this queue.
// Register queues before starting work, so process cleanup also sees queued opens.
const commandQueues = new Map();
/** clientId → the command running now for that task, and since when. */
const running = new Map();
// Past this, a task's command is stuck rather than slow: every Chrome call it
// makes has its own deadline, and only a prompt waiting on the user runs
// longer. The native host gives up on a call at about this point anyway.
const STUCK_COMMAND_MS = 20000;
function enqueue(clientId, task) {
  const run = (commandQueues.get(clientId) ?? Promise.resolve()).then(task);
  const tail = run.catch(() => {});
  commandQueues.set(clientId, tail);
  void tail.then(() => {
    if (commandQueues.get(clientId) === tail) commandQueues.delete(clientId);
  });
  return run;
}

async function ensureGroup(clientId, tabId) {
    const state = clientState(clientId);
    // Re-create the group if the user dismissed it or Chrome dropped it.
    if (state.groupId !== null) {
      try {
        await chrome.tabGroups.get(state.groupId);
      } catch {
        state.groupId = null;
      }
    }
    if (state.groupId === null) {
      state.groupId = await chrome.tabs.group({ tabIds: [tabId] });
      await chrome.tabGroups.update(state.groupId, {
        title: state.sessionId ? `${GROUP_TITLE} · ${state.sessionId}` : GROUP_TITLE,
        color: groupColorFor(clientId),
      });
    } else {
      await chrome.tabs.group({ groupId: state.groupId, tabIds: [tabId] });
    }
    // Agent tabs get the pointer favicon (not the MT toolbar logo) as soon as
    // they join the group, so the strip reads as "agent-owned" before the first click.
    await markTab(tabId);
    await persistOwnedState();
    return state.groupId;
}

/// The normal browser window an agent tab belongs in: the task's group's, or
/// the one the user was last in. Only normal windows hold tab groups; a
/// popup, or an installed web app's window, refuses them (#59).
async function normalWindowFor(clientId) {
  const groupId = clientState(clientId).groupId;
  if (groupId !== null) {
    try {
      const group = await chrome.tabGroups.get(groupId);
      const win = await chrome.windows.get(group.windowId);
      if (win.type === "normal") return win.id;
    } catch {
      // The group is gone; ensureGroup makes a new one.
    }
  }
  try {
    return (await chrome.windows.getLastFocused({ windowTypes: ["normal"] }))?.id ?? null;
  } catch {
    return null;
  }
}

/// Whether this profile has a normal browser window open. Chrome can run this
/// extension with none: every window closed while Chrome stays in the
/// background, or only the "Who's using Chrome?" profile chooser showing.
async function hasNormalWindow() {
  try {
    return (await chrome.windows.getAll({ windowTypes: ["normal"] })).length > 0;
  } catch {
    return true; // Unknown: let tabs.create say what is wrong.
  }
}

async function openTab(clientId, url) {
  const windowId = await normalWindowFor(clientId);
  let created;
  let windowNote = null;
  if (windowId === null && !(await hasNormalWindow())) {
    // tabs.create would fail with a bare "No current window" (#118). The
    // agent asked for a tab in this profile, so give it a window of its own,
    // left unfocused so the user's foreground app keeps the keyboard.
    const win = await chrome.windows.create({ url: url || "about:blank", focused: false, type: "normal" });
    created = win.tabs?.[0] ?? (await chrome.tabs.query({ windowId: win.id }))[0];
    if (!created) throw new Error(`Chrome opened window ${win.id} for the tab but reports no tab in it`);
    windowNote =
      `this Chrome profile had no browser window open (Chrome was running in the background, or only its ` +
      `"Who's using Chrome?" profile chooser was showing), so a new window was opened for the tab`;
  } else {
    // active:false is the whole point — the user stays on whatever they were doing.
    created = await chrome.tabs.create({
      url: url || "about:blank",
      active: false,
      ...(windowId !== null ? { windowId } : {}),
    });
  }
  // The tab exists from here on: own it before anything else can fail, so a
  // failure below still leaves it the task's, closed with the task's cleanup.
  const state = clientState(clientId);
  state.tabs.add(created.id);
  tabOwner.set(created.id, clientId);
  await persistOwnedState();
  keepBadged(created.id);
  let tab = created;
  let note = null;
  try {
    // An installed web app can capture the URL into its own window (an
    // installed LinkedIn app, say). Bring the tab back to a normal window.
    tab = await chrome.tabs.get(created.id);
    const win = await chrome.windows.get(tab.windowId);
    if (win.type !== "normal" && windowId !== null) {
      await chrome.tabs.move(tab.id, { windowId, index: -1 });
      tab = await chrome.tabs.get(tab.id);
    }
    await ensureGroup(clientId, tab.id);
  } catch (error) {
    // Opening worked; only the group did not. Say so instead of failing a
    // call whose tab is already open (#59).
    note =
      `the tab is open, but Chrome would not add it to the agent's tab group ` +
      `(${error?.message || error}). It is still this task's tab and is closed with it`;
  }
  const notes = [windowNote, note].filter(Boolean).join(". ");
  return {
    tabId: tab.id,
    url: tab.url,
    title: tab.title,
    clientId,
    ...(note ? { grouped: false } : {}),
    ...(notes ? { note: notes } : {}),
  };
}

/// Pages replace their favicon on load (Spotify, YouTube, …). Re-apply the
/// pointer whenever the document finishes, and also when the tab's own icon
/// changes, so the strip stays on the agent cursor rather than the site logo.
function keepBadged(tabId) {
  chrome.tabs.onUpdated.addListener(function badge(id, info) {
    if (id !== tabId) return;
    if (info.status === "complete" || info.favIconUrl) markTab(tabId);
    if (!tabOwner.has(tabId)) chrome.tabs.onUpdated.removeListener(badge);
  });
}

/**
 * When the agent last clicked or pressed a key in a tab, by tab id. A tab that
 * opens from one of the agent's tabs shortly after such an action was opened by
 * the agent (a target=_blank link, a window.open popup), so it belongs to that
 * task. Without the time bound, a link the user clicks in a tab the agent holds
 * would be claimed too — and then closed by the agent's cleanup.
 *
 * @type {Map<number, { clientId: string, at: number }>}
 */
const agentInputAt = new Map();
const CHILD_TAB_WINDOW_MS = 10_000;

function noteAgentInput(clientId, tabId) {
  agentInputAt.set(tabId, { clientId, at: Date.now() });
}

/// Take ownership of a tab the agent's own action opened. It is agent-created,
/// not adopted, so the task's cleanup closes it like any tab it opened itself.
function claimChildTab(tab) {
  const openerId = tab.openerTabId;
  if (typeof tab.id !== "number" || typeof openerId !== "number") return;
  if (tabOwner.has(tab.id)) return;
  const input = agentInputAt.get(openerId);
  if (!input || Date.now() - input.at > CHILD_TAB_WINDOW_MS) return;
  const clientId = tabOwner.get(openerId);
  // The opener changed hands (released, closed) since the action.
  if (clientId === undefined || clientId !== input.clientId) return;
  // Ownership is recorded now, synchronously, so a list_tabs or cleanup that is
  // already queued sees the child; grouping waits its turn in the task's queue.
  const state = clientState(clientId);
  state.tabs.add(tab.id);
  tabOwner.set(tab.id, clientId);
  void persistOwnedState();
  keepBadged(tab.id);
  void enqueue(clientId, async () => {
    if (tabOwner.get(tab.id) !== clientId) return;
    try {
      await ensureGroup(clientId, tab.id);
    } catch {
      // A popup window cannot hold a tab group. The tab is still the task's,
      // and cleanup closes it wherever it is.
      await markTab(tab.id).catch(() => {});
    }
  }).catch(() => {});
}

async function listTabs(clientId, all = false) {
  const state = clientState(clientId);
  const out = [];
  if (all) {
    // Every tab in every window, so the agent can pick one the user already has
    // open and adopt it with use_tab. Ownership is reported per tab rather than
    // filtered out: an unowned row is still a valid use_tab target.
    for (const tab of await chrome.tabs.query({})) {
      if (typeof tab.id !== "number") continue;
      const owner = tabOwner.get(tab.id);
      out.push({
        tabId: tab.id,
        windowId: tab.windowId,
        title: tab.title,
        url: tab.url,
        active: tab.active,
        owned: owner === clientId,
        adopted: state.adopted.has(tab.id),
        // A tab held by a peer MCP client is not ours to take.
        otherAgent: owner !== undefined && owner !== clientId,
        // ...unless that client is this task in another server process (#106).
        sameSession: sameSessionHolder(clientId, tab.id) !== null,
        attachable: isAttachable(tab.url),
      });
    }
    return { groupId: state.groupId, tabs: out, clientId, scope: "all", recentlyClosed: recentClosures() };
  }
  // Snapshot first: the loop drops ids for tabs the user closed behind us.
  const known = Array.from(state.tabs);
  for (const tabId of known) {
    try {
      const tab = await chrome.tabs.get(tabId);
      out.push({
        tabId,
        title: tab.title,
        url: tab.url,
        active: tab.active,
        owned: true,
        adopted: state.adopted.has(tabId),
      });
    } catch {
      forgetTab(clientId, tabId);
    }
  }
  return { groupId: state.groupId, tabs: out, clientId, scope: "agent", recentlyClosed: recentClosures() };
}

/// Chrome refuses a debugger attach on its own pages and on the Web Store, so
/// adopting one would hand back a tab_id that fails on the first snapshot.
function isAttachable(url) {
  const target = String(url || "");
  if (!target || target === "about:blank") return true;
  if (/^(chrome|devtools|chrome-extension|edge|about):/i.test(target)) return false;
  if (/^https:\/\/chromewebstore\.google\.com\//i.test(target)) return false;
  if (/^https:\/\/chrome\.google\.com\/webstore/i.test(target)) return false;
  return true;
}

/// Drop every trace of one tab from one client's bookkeeping.
function forgetTab(clientId, tabId) {
  const state = clients.get(clientId);
  if (state) {
    state.tabs.delete(tabId);
    state.adopted.delete(tabId);
  }
  if (tabOwner.get(tabId) === clientId) {
    tabOwner.delete(tabId);
    attached.delete(tabId);
    forgetPage(tabId);
  }
}

/// Take over a tab the user already had open. The tab keeps its place in the
/// strip — no group move, no activation, no reload — because the user may be
/// looking straight at it.
async function adoptTab(clientId, tabId) {
  if (typeof tabId !== "number") throw new Error("tabId is required");
  const tab = await chrome.tabs.get(tabId).catch(() => {
    throw new Error(`there is no open tab with id ${tabId} — call list_tabs with all:true`);
  });
  if (!isAttachable(tab.url)) {
    throw new Error(`Chrome does not allow automating ${tab.url || "that page"}`);
  }
  const owner = tabOwner.get(tabId);
  let takenFrom = null;
  if (owner !== undefined && owner !== clientId) {
    const twin = sameSessionHolder(clientId, tabId);
    if (!twin) {
      const holder = clients.get(owner);
      const who = holder ? ` (${closerName(holder)})` : "";
      throw new Error(`tab ${tabId} is already being used by another agent${who}`);
    }
    // A server with this session_id that is still mid-command is alive and
    // driving the tab; taking it now would put two drivers on one page.
    const busy = running.get(owner);
    if (busy) {
      throw new Error(
        `tab ${tabId} is held by ${closerName(twin.state)}, another MCP server process with this session_id, ` +
          `and its ${busy.command} is still running (${Math.round((Date.now() - busy.since) / 1000)} s). ` +
          "Call browser_use_tab again once that call returns or times out",
      );
    }
    takenFrom = closerName(twin.state);
    await takeOver(clientId, owner, tabId);
  }
  const state = clientState(clientId);
  const alreadyOwned = state.tabs.has(tabId);
  state.tabs.add(tabId);
  tabOwner.set(tabId, clientId);
  // Only tabs that arrived through adoption are release-on-cleanup; one that
  // the agent opened itself stays agent-created even if use_tab is called on it.
  if (!alreadyOwned) state.adopted.add(tabId);
  await persistOwnedState();
  // Badge it the way agent-opened tabs are badged: with a user tab especially,
  // the strip is the only place they can see the agent has it.
  if (state.adopted.has(tabId)) await markTab(tabId);
  return {
    tabId,
    url: tab.url,
    title: tab.title,
    windowId: tab.windowId,
    adopted: state.adopted.has(tabId),
    clientId,
    ...(takenFrom ? { takenBack: true, from: takenFrom } : {}),
  };
}

/// Move one tab from another process's client for the same task to this one
/// (#106). A tab that was the user's stays the user's (released on cleanup,
/// never closed); one an agent opened joins this client's group and closes
/// with its cleanup. The previous holder's cleanup no longer touches it.
async function takeOver(clientId, previousId, tabId) {
  const previous = clients.get(previousId);
  const wasAdopted = previous?.adopted.has(tabId) ?? false;
  previous?.tabs.delete(tabId);
  previous?.adopted.delete(tabId);
  const state = clientState(clientId);
  state.tabs.add(tabId);
  if (wasAdopted) state.adopted.add(tabId);
  tabOwner.set(tabId, clientId);
  if (previous && previous.tabs.size === 0) {
    // Its group empties as the tab moves, and Chrome drops an empty group.
    if (!wasAdopted) previous.groupId = null;
    if (previous.groupId === null) clients.delete(previousId);
  }
  if (!wasAdopted) {
    try {
      await ensureGroup(clientId, tabId);
    } catch {
      // A window that refuses groups (#59): the tab is still this task's.
    }
  }
  await persistOwnedState();
}

/// Hand one of the agent's tabs to the user: detach the debugger, clear the
/// agent cursor, restore the favicon we replaced. An adopted tab goes back as
/// it was. A tab the agent opened is handed off (#93): it leaves the agent's
/// group and stays open where it is, the user's tab from now on, so no
/// cleanup closes it, not even the one that runs when the MCP server exits.
async function releaseTab(clientId, tabId) {
  const state = clientState(clientId);
  if (!state.tabs.has(tabId)) throw notOwnedError(tabId, clientId);
  const handedOff = !state.adopted.has(tabId);
  await hideCursor(tabId);
  await detachTab(tabId);
  await unmarkTab(tabId);
  if (handedOff) {
    try {
      await chrome.tabs.ungroup([tabId]);
    } catch {
      // Not in a group (a popup window), or already gone.
    }
  }
  forgetTab(clientId, tabId);
  if (state.tabs.size === 0 && state.groupId === null) clients.delete(clientId);
  await persistOwnedState();
  return { released: tabId, clientId, handedOff };
}

/// Close the agent tabs one client has right now. Only mutates that client's
/// ownership so a peer MCP client's tabs survive.
async function closeAllTabs(clientId, reason = "close_all_tabs") {
  const state = clientState(clientId);
  const expectedGroupId = state.groupId;
  let released = 0;
  let closed = 0;
  for (const id of Array.from(state.tabs)) {
    if (tabOwner.get(id) !== clientId) continue;
    // An adopted tab is the user's. Cleanup hands it back; it is never closed,
    // which is the whole reason adoption is tracked separately from ownership.
    if (state.adopted.has(id)) {
      await hideCursor(id);
      await detachTab(id);
      await unmarkTab(id);
      forgetTab(clientId, id);
      released += 1;
      continue;
    }
    closed += 1;
    await noteClosed(clientId, id, reason);
    state.tabs.delete(id);
    tabOwner.delete(id);
    attached.delete(id);
    forgetPage(id);
    try {
      await chrome.tabs.remove(id);
    } catch {
      // Already closed by the user; nothing to do.
    }
  }
  if (expectedGroupId !== null && state.groupId === expectedGroupId) {
    try {
      const remaining = await chrome.tabs.query({ groupId: expectedGroupId });
      // Ungroup stragglers that are not part of this client's owned set — a
      // reconnect may already have placed new agent tabs in this same group.
      const leftover = remaining.filter((t) => !state.tabs.has(t.id));
      if (leftover.length) {
        await chrome.tabs.ungroup(leftover.map((t) => t.id));
        // They are out of the agent group now, so they should stop wearing its
        // pointer. A client that still owns one re-badges on its next command.
        for (const t of leftover) await unmarkTab(t.id);
      }
    } catch {
      // The group is already gone.
    }
    if (state.groupId === expectedGroupId && state.tabs.size === 0) {
      state.groupId = null;
    }
  }
  if (state.tabs.size === 0 && state.groupId === null) {
    clients.delete(clientId);
  }
  await persistOwnedState();
  return { closed, released, clientId };
}

function assertOwned(clientId, tabId) {
  if (tabOwner.get(tabId) !== clientId) throw notOwnedError(tabId, clientId);
}

// ── DevTools protocol ───────────────────────────────────────────────────────

async function attach(tabId) {
  if (attached.has(tabId)) return;
  await chrome.debugger.attach({ tabId }, "1.3");
  attached.add(tabId);
  // A tab Chrome is not showing gets no frames, and Chrome holds or drops the
  // real input sent to it: a mouse press never lands, and keys reach the page
  // without their editing action (select all, delete, caret moves). Focus
  // emulation makes Chrome treat the tab as shown and focused for as long as
  // this debugger session lasts, the way it renders a tab that is being
  // captured. It does not select the tab, raise its window or take focus from
  // the user's own tab; detaching (release, close, the user cancelling the
  // debugging bar) ends it. A Chrome that refuses it still works through the
  // page-event fallbacks.
  try {
    await withDeadline(
      chrome.debugger.sendCommand({ tabId }, "Emulation.setFocusEmulationEnabled", { enabled: true }),
      "Emulation.setFocusEmulationEnabled",
    );
  } catch {
    // Older Chrome, or a session Chrome ended at once.
  }
  await watchFrames(tabId);
  await watchPage(tabId);
  // A page that loaded while Chrome was not drawing it has done no frame work
  // yet. Web-component apps (Stencil, which Fathom uses) keep every component
  // `visibility: hidden` until its first frame hydrates it, so read at once it
  // is a page with no text and no controls (#63). Let it draw first.
  await nextFrames(tabId);
}

/// True after `frames` animation frames in the page, false after `ms` without.
/// Never throws: a page that will not answer is the caller's next command's problem.
async function nextFrames(tabId, ms = 300, frames = 2) {
  try {
    const res = await withDeadline(
      chrome.debugger.sendCommand({ tabId }, "Runtime.evaluate", {
        expression: `new Promise((done) => {
          const timer = setTimeout(() => done(false), ${ms});
          let left = ${frames};
          const drawn = () => {
            if (--left > 0) return requestAnimationFrame(drawn);
            clearTimeout(timer);
            done(true);
          };
          requestAnimationFrame(drawn);
        })`,
        awaitPromise: true,
        returnByValue: true,
        timeout: EVALUATE_TIMEOUT_MS,
      }),
      "waiting for the page to draw",
      ms + 1000,
    );
    return res?.result?.value === true;
  } catch {
    return false;
  }
}

// A page reports itself hidden when Chrome is not drawing it: its window is
// minimized or covered and focus emulation did not take (an older Chrome, or
// a session that lost it). Nothing that waits for a frame runs there.
const NOT_DRAWN_NOTE =
  "Chrome is not drawing this tab (the page reports itself hidden: its window is minimized or covered, " +
  "and Chrome would not treat it as shown for the agent). A page that reveals its content on its first " +
  "drawn frame, such as a web-component app, shows nothing until then. Restore or uncover the tab's " +
  "Chrome window, then try again";

/// Ask Chrome again to treat the tab as shown, then give the page its frames.
/// True when the page draws frames again.
async function redraw(tabId) {
  try {
    await send(tabId, "Emulation.setFocusEmulationEnabled", { enabled: false });
    await send(tabId, "Emulation.setFocusEmulationEnabled", { enabled: true });
  } catch {
    // Refused: the frame check below says whether it is drawn anyway.
  }
  return nextFrames(tabId, 500);
}

// Chrome ends a session on its own when the user cancels the "is debugging
// this browser" bar, DevTools takes the tab, or the renderer goes away.
// Forget it, so the next command attaches again instead of failing forever.
chrome.debugger.onDetach.addListener((source) => {
  if (source.tabId === undefined) return;
  if (source.sessionId) {
    childSessions.get(source.tabId)?.delete(source.sessionId);
    return;
  }
  attached.delete(source.tabId);
  forgetPage(source.tabId);
  forgetFrames(source.tabId);
});

// ── frames ──────────────────────────────────────────────────────────────────
//
// A page's controls and text can live in frames: a support chat, a payment
// form or a sign-in box embedded from another site. Each frame is its own
// document, so nothing evaluated in the page reaches into it. Two kinds:
//
//   - A frame from the same site runs in the page's renderer. It is in the
//     tab's own Page.getFrameTree, and Page.createIsolatedWorld gives an
//     execution context in it without turning Runtime on (see the note on
//     Runtime under "JavaScript dialogs and page problems"). The world is
//     named, so Chrome hands back the same one every time.
//   - A frame from another site runs in a renderer of its own (an out-of-
//     process iframe). Target.setAutoAttach with flatten gives the debugger a
//     session for each, addressed as { tabId, sessionId }; it evaluates in that
//     frame's document by default, and frames nested in it from its own site
//     are reached through isolated worlds in that session again.
//
// Input never goes to a frame's session. Mouse events are sent to the tab at
// page coordinates and Chrome routes them by hit test, keys and text go to
// whichever frame has focus, the same way a person's input does. So an
// element's position in a frame is its position in the frame's document plus
// the frame's own place in its parent, all the way up.
//
// Indices stay plain numbers. A snapshot numbers the page's elements first,
// then each frame's in document order, and remembers which frame holds which
// range, so browser_click, browser_fill and browser_upload_file act in the
// right document.

/** tabId → sessionId → { targetId, parent: the session holding its parent frame (undefined = the tab), url }. */
const childSessions = new Map();
/** tabId → Set of promises for child sessions still being set up. */
const childSetups = new Map();
/** tabId → [{ start, end, frame }]: which frame holds which snapshot indices. */
const frameIndexes = new Map();
/** Isolated world the extension's scripts run in inside same-site frames. */
const FRAME_WORLD = "munim-computer-use";
/** Most frames one call searches; pages with dozens of ad frames stop here. */
const FRAME_LIMIT = 40;

function debuggee(tabId, session) {
  return session ? { tabId, sessionId: session } : { tabId };
}

/// Ask Chrome for a session per out-of-process frame, now and as frames come.
/// Only iframes: workers and the like are not pages the agent reads. A Chrome
/// that refuses still works on the page itself and its same-site frames.
async function watchFrames(tabId) {
  childSessions.set(tabId, new Map());
  // chrome.debugger addresses a child session from Chrome 125 on. An older
  // Chrome would ignore the sessionId and run a frame's scripts in the page.
  if (chromeMajor() < 125) return;
  try {
    await withDeadline(
      chrome.debugger.sendCommand({ tabId }, "Target.setAutoAttach", {
        autoAttach: true, waitForDebuggerOnStart: false, flatten: true, filter: [{ type: "iframe" }],
      }),
      "Target.setAutoAttach",
      WATCH_TIMEOUT_MS,
    );
  } catch {
    // Older Chrome: frames from other sites stay out of reach.
  }
}

function chromeMajor() {
  const match = /Chrom(?:e|ium)\/(\d+)/.exec(globalThis.navigator?.userAgent ?? "");
  return match ? Number(match[1]) : 0;
}

function forgetFrames(tabId) {
  childSessions.delete(tabId);
  childSetups.delete(tabId);
  frameIndexes.delete(tabId);
}

/// A frame from another site got its own session. Set it up the way the tab
/// is: treated as shown and focused, and watching for frames nested in it.
function adoptChildSession(tabId, parent, params) {
  const sessions = childSessions.get(tabId);
  if (!sessions || params?.targetInfo?.type !== "iframe") return;
  const session = params.sessionId;
  sessions.set(session, { targetId: params.targetInfo.targetId, parent, url: params.targetInfo.url || "" });
  const target = { tabId, sessionId: session };
  const setup = Promise.all([
    withDeadline(chrome.debugger.sendCommand(target, "Emulation.setFocusEmulationEnabled", { enabled: true }),
      "Emulation.setFocusEmulationEnabled", WATCH_TIMEOUT_MS).catch(() => {}),
    withDeadline(chrome.debugger.sendCommand(target, "Target.setAutoAttach", {
      autoAttach: true, waitForDebuggerOnStart: false, flatten: true, filter: [{ type: "iframe" }],
    }), "Target.setAutoAttach", WATCH_TIMEOUT_MS).catch(() => {}),
  ]);
  if (!childSetups.has(tabId)) childSetups.set(tabId, new Set());
  const pending = childSetups.get(tabId);
  pending.add(setup);
  void setup.finally(() => pending.delete(setup));
}

function onTargetEvent(source, method, params) {
  const sessions = childSessions.get(source.tabId);
  if (!sessions) return;
  if (method === "Target.attachedToTarget") {
    adoptChildSession(source.tabId, source.sessionId, params);
  } else if (method === "Target.detachedFromTarget") {
    sessions.delete(params?.sessionId);
  } else if (method === "Target.targetInfoChanged") {
    for (const info of sessions.values()) {
      if (info.targetId === params?.targetInfo?.targetId) info.url = params.targetInfo.url || info.url;
    }
  }
}

/**
 * Every document in the tab, the page first, then its frames depth first in
 * document order: { id, session, world, parentId, parentSession, depth }. A
 * same-site frame is evaluated in the isolated world (`world`), an out-of-
 * process one in its session's own document. Frames whose documents cannot be
 * listed (a session Chrome is tearing down) are left out.
 */
async function tabFrames(tabId) {
  await withDeadline(attach(tabId), "attaching to the tab");
  await Promise.allSettled([...(childSetups.get(tabId) ?? [])]);
  const byId = new Map();
  const children = new Map();
  const add = (node, session, isRoot) => {
    const frame = node.frame;
    byId.set(frame.id, {
      id: frame.id, session, world: !isRoot, parentId: frame.parentId ?? null,
      // A same-site frame's parent is in the same session; the root of an
      // out-of-process frame's session has its parent in the session above.
      parentSession: isRoot ? childSessions.get(tabId)?.get(session)?.parent : session,
      url: frame.url || "",
    });
    if (frame.parentId) {
      if (!children.has(frame.parentId)) children.set(frame.parentId, []);
      children.get(frame.parentId).push(frame.id);
    }
    for (const child of node.childFrames || []) add(child, session, false);
  };
  const main = await send(tabId, "Page.getFrameTree");
  add(main.frameTree, undefined, true);
  byId.get(main.frameTree.frame.id).main = true;
  const trees = await Promise.all([...(childSessions.get(tabId)?.keys() ?? [])].map((session) =>
    send(tabId, "Page.getFrameTree", {}, session).then((tree) => [session, tree]).catch(() => null)));
  for (const entry of trees) {
    if (!entry) continue;
    const [session, tree] = entry;
    // The page's own tree can list an out-of-process frame too; its session
    // is the one that can evaluate in it.
    const known = byId.get(tree.frameTree.frame.id);
    if (known) {
      const siblings = children.get(known.parentId);
      if (siblings) siblings.splice(siblings.indexOf(known.id), 1);
    }
    add(tree.frameTree, session, true);
  }
  const out = [];
  const visit = (id, depth) => {
    const frame = byId.get(id);
    if (!frame || out.length > FRAME_LIMIT) return;
    out.push({ ...frame, depth });
    for (const child of children.get(id) || []) visit(child, depth + 1);
  };
  visit(main.frameTree.frame.id, 0);
  return out;
}

/// Evaluate in one of the tab's documents. `frame` is undefined (or the main
/// frame) for the page itself.
async function evaluateIn(tabId, frame, params, deadlineMs = undefined) {
  if (!frame || frame.main) return send(tabId, "Runtime.evaluate", params, undefined, deadlineMs);
  if (!frame.world) return send(tabId, "Runtime.evaluate", params, frame.session, deadlineMs);
  const world = await send(tabId, "Page.createIsolatedWorld",
    { frameId: frame.id, worldName: FRAME_WORLD, grantUniveralAccess: false }, frame.session);
  return send(tabId, "Runtime.evaluate", { ...params, contextId: world.executionContextId }, frame.session, deadlineMs);
}

/**
 * Called on a frame's owner element (<iframe>, <frame>): where its document
 * starts in the owner's own viewport (inside the border and padding), its
 * size, a name a person would know it by, whether it is shown, and whether
 * the parent's last snapshot listed it as in scope (not behind a dialog).
 */
function frameOwnerInPage(visible) {
  const r = this.getBoundingClientRect();
  const style = getComputedStyle(this);
  const px = (value) => parseFloat(value) || 0;
  const left = r.left + px(style.borderLeftWidth) + px(style.paddingLeft);
  const top = r.top + px(style.borderTopWidth) + px(style.paddingTop);
  const right = r.right - px(style.borderRightWidth) - px(style.paddingRight);
  const bottom = r.bottom - px(style.borderBottomWidth) - px(style.paddingBottom);
  const name = (this.getAttribute("title") || this.getAttribute("aria-label") || this.getAttribute("name") || "")
    .replace(/\s+/g, " ").trim().slice(0, 60);
  return {
    left, top, width: Math.max(0, right - left), height: Math.max(0, bottom - top), name,
    outer: { width: r.width, height: r.height },
    shown: visible(this) === true, listed: this.hasAttribute("data-cu-frame"),
    view: { width: innerWidth, height: innerHeight },
  };
}

/// Where a frame sits: its owner element's box in the parent's viewport, or
/// null when Chrome no longer knows the frame.
async function frameOwner(tabId, frame) {
  try {
    const owner = await send(tabId, "DOM.getFrameOwner", { frameId: frame.id }, frame.parentSession);
    const resolved = await send(tabId, "DOM.resolveNode", { backendNodeId: owner.backendNodeId }, frame.parentSession);
    const objectId = resolved?.object?.objectId;
    if (!objectId) return null;
    try {
      // Functions cannot be passed as arguments, so the visibility check goes
      // in as source.
      const res = await send(tabId, "Runtime.callFunctionOn", {
        objectId, returnByValue: true,
        functionDeclaration: `function () { return (${frameOwnerInPage.toString()}).call(this, ${isElementVisibleInPage.toString()}); }`,
      }, frame.parentSession);
      return res?.result?.value ?? null;
    } finally {
      send(tabId, "Runtime.releaseObject", { objectId }, frame.parentSession).catch(() => {});
    }
  } catch {
    return null;
  }
}

/**
 * The tab's frames with where each one is on the page: `offset` adds a point
 * in the frame's document to page coordinates, `clip` is the part of the page
 * the frame shows (clipped by every frame around it), `label` names it, and
 * `reachable` says whether it is shown at all. With `scoped`, a frame its
 * parent's snapshot left out (hidden, or behind that page's dialog) is not
 * reachable either. The page itself comes first.
 */
async function placedFrames(tabId, { scoped = false } = {}) {
  const frames = await tabFrames(tabId);
  const placed = new Map();
  const out = [];
  for (const frame of frames) {
    if (frame.main) {
      const entry = { ...frame, offset: { x: 0, y: 0 }, clip: null, reachable: true, label: "" };
      placed.set(frame.id, entry);
      out.push(entry);
      continue;
    }
    const parent = placed.get(frame.parentId);
    if (!parent) continue;
    const owner = parent.reachable ? await frameOwner(tabId, frame) : null;
    const offset = owner ? { x: parent.offset.x + owner.left, y: parent.offset.y + owner.top } : parent.offset;
    let clip = owner ? { left: offset.x, top: offset.y, right: offset.x + owner.width, bottom: offset.y + owner.height } : null;
    // The parent's own viewport clips the frame too.
    if (clip && owner?.view) {
      const viewport = { left: parent.offset.x, top: parent.offset.y,
        right: parent.offset.x + owner.view.width, bottom: parent.offset.y + owner.view.height };
      const outer = parent.clip ?? viewport;
      clip = {
        left: Math.max(clip.left, outer.left, viewport.left), top: Math.max(clip.top, outer.top, viewport.top),
        right: Math.min(clip.right, outer.right, viewport.right), bottom: Math.min(clip.bottom, outer.bottom, viewport.bottom),
      };
    }
    const reachable = !!owner && owner.shown && owner.width >= 2 && owner.height >= 2 && (!scoped || owner.listed);
    const entry = {
      ...frame, offset, clip, reachable,
      // Shown parent, but Chrome would not say where the frame is: it could
      // not be searched, which is not the same as hidden.
      unknown: !owner && parent.reachable,
      label: owner?.name || "",
      outer: owner?.outer ?? null,
    };
    placed.set(frame.id, entry);
    out.push(entry);
  }
  return out;
}

/// What the agent is told a frame is: its owner's name, else its document's
/// title, else its site.
function frameName(frame, title) {
  if (frame.label) return frame.label;
  if (title && String(title).trim()) return String(title).replace(/\s+/g, " ").trim().slice(0, 60);
  try {
    return new URL(frame.url).host || "frame";
  } catch {
    return "frame";
  }
}

/// A frame's name as a snapshot gives it, for a frame from tabFrames (which
/// does not look at owners): its owner's name, else its title, else its site.
async function nameOfFrame(tabId, frame) {
  const owner = await frameOwner(tabId, frame);
  const title = await evaluateIn(tabId, frame, { expression: "document.title", returnByValue: true }).catch(() => null);
  return frameName({ ...frame, label: owner?.name || "" }, title?.result?.value);
}

/// The frame holding a snapshot index, or undefined for the page itself.
function frameForIndex(tabId, index) {
  const ranges = frameIndexes.get(tabId);
  const hit = ranges?.find((range) => index >= range.start && index < range.end);
  return hit?.frame?.main ? undefined : hit?.frame;
}

/// A frame's current offset on the page, after a script in it may have
/// scrolled. Null when the frame is gone or no longer shown.
async function currentPlacement(tabId, frame) {
  const frames = await placedFrames(tabId);
  const now = frames.find((entry) => entry.id === frame.id && entry.session === frame.session);
  return now?.reachable ? now : null;
}

// ── JavaScript dialogs and page problems ────────────────────────────────────
//
// alert(), confirm(), prompt() and beforeunload are browser dialogs, not DOM:
// no snapshot can see them, and while one is open the page runs nothing else.
// The Page domain reports them (Page.javascriptDialogOpening/Closed) and
// Page.handleJavaScriptDialog answers them without activating the tab or
// sending OS input.
//
// What Chrome does, checked on Chrome 151 (Chrome for Testing, headed and
// headless) with the tab in the background and a debugger attached:
//   - A dialog in a background tab is not dismissed by Chrome, with or without
//     the Page domain. It stays open, Chrome shows it to the user when they
//     switch to the tab (the event says hasBrowserHandler: true), and the page
//     is paused: Runtime.evaluate and Page.captureScreenshot do not answer, nor
//     does the Input.dispatchMouseEvent whose click opened it, until it closes.
//   - The user can still answer it in Chrome; Page.javascriptDialogClosed then
//     arrives without the agent having acted.
//   - A dialog that opened before the agent attached is not reported: Page.enable
//     itself does not answer while it is open, and Page.handleJavaScriptDialog
//     says no dialog is showing. Only the user can answer that one.
//
// Failed requests come from Log, on from the moment the agent attaches: Chrome
// logs every net error and HTTP error status there, documents included, with
// the URL. Log reports only failures, so nothing is sent per successful
// request, which is why the Network domain is not used: it would stream every
// request with its headers to the extension. Log.enable also replays what
// Chrome still holds for the current document; those entries are kept and
// marked as earlier than the capture.
//
// Exceptions and console errors come from Runtime, and Runtime is NOT left on.
// A page can tell that a debugger has Runtime enabled (the best-known probe
// logs an Error whose stack getter fires when DevTools serializes console
// arguments), and the user's signed-in sites are the ones that flag accounts
// for it. Chrome keeps each document's console messages and exceptions anyway,
// whether or not anyone listens, and replays them on Runtime.enable. So
// browser_page_errors turns Runtime on, takes the replay, and turns it off
// again: what it lists is what the page has logged since it loaded, as far as
// Chrome kept it. The replay itself serializes the stored messages, so a page
// with such a probe can still notice that moment; it cannot notice the hours
// in between.

/** tabId → the dialog open in that tab now. */
const dialogs = new Map();
/** tabId → the last dialog that closed, so a stale dialog_id can say why. */
const closedDialogs = new Map();
/** tabId → listeners waiting for a dialog to open (see whileNoDialog). */
const dialogListeners = new Map();
let dialogCount = 0;
/** tabId → { since, entries, dropped }: failed requests and other logged errors since the agent attached. */
const captures = new Map();
/** tabId → { since, entries, dropped }: what one browser_page_errors call is taking from Chrome's replay. */
const replays = new Map();
// How long the replay keeps arriving after Runtime.enable answers. Chrome sends
// it before the reply; the slack covers the hop to the service worker.
const REPLAY_SETTLE_MS = 100;
const PAGE_PROBLEM_LIMIT = 50;
const PAGE_PROBLEM_TEXT = 300;
const DIALOG_MESSAGE_MAX = 2000;
// Short: a page already paused behind a dialog never answers these, and the
// attach that sends them must finish within its own deadline.
const WATCH_TIMEOUT_MS = 3000;

/// Start a fresh capture for a newly attached tab and turn on the domains that
/// report dialogs and failed requests. Runtime stays off (see above). A Chrome
/// that refuses one still works; it just reports less.
async function watchPage(tabId) {
  captures.set(tabId, { since: Date.now(), entries: [], dropped: 0 });
  await Promise.all(["Page.enable", "Log.enable"].map((method) =>
    withDeadline(chrome.debugger.sendCommand({ tabId }, method), method, WATCH_TIMEOUT_MS).catch(() => {})));
}

/// Drop a tab's dialog state and capture: it was released, closed or detached.
function forgetPage(tabId) {
  dialogs.delete(tabId);
  closedDialogs.delete(tabId);
  dialogListeners.delete(tabId);
  captures.delete(tabId);
  replays.delete(tabId);
  netCaptures.delete(tabId);
  dragWaiters.delete(tabId);
}

/// What the agent is shown of a dialog. A prompt's default text is part of
/// what the page asked, so it is shown too; what the user typed never is.
function publicDialog(dialog) {
  return {
    id: dialog.id, type: dialog.type, message: dialog.message,
    ...(dialog.type === "prompt" ? { defaultPrompt: dialog.defaultPrompt } : {}),
  };
}

function dialogLabel(dialog) {
  return `JavaScript ${dialog.type} dialog ${dialog.id}: "${dialog.message}"`;
}

/// For a command that would have run in a page already paused by a dialog.
function dialogPendingError(tabId, dialog) {
  const error = new Error(
    `not started: tab ${tabId} is showing a ${dialogLabel(dialog)}. The page is paused until it is answered, ` +
      `so nothing else can run in it: call browser_handle_dialog with dialog_id=${dialog.id} to accept or dismiss it`,
  );
  error.dialog = dialog;
  return error;
}

/// For a command that was running when the page opened a dialog.
function dialogOpenedError(tabId, dialog) {
  const error = new Error(
    `the page in tab ${tabId} opened a ${dialogLabel(dialog)} while the agent was acting on it. The action ` +
      "reached the page, but whether all of it ran is unknown, and the page is paused until the dialog is " +
      `answered: call browser_handle_dialog with dialog_id=${dialog.id} to accept or dismiss it, then look at the ` +
      "page before doing anything again",
  );
  error.dialog = dialog;
  error.opened = true;
  return error;
}

/// The result of a click or key press that made the page open a dialog. The
/// press reached the page (that is what opened it), so it is reported as done,
/// with the dialog, rather than as a failure.
function openedDialog(dialog, result = {}) {
  const note = `the page opened a ${dialogLabel(dialog)} and is paused until it is answered: ` +
    `call browser_handle_dialog with dialog_id=${dialog.id} to accept or dismiss it`;
  return { ...result, jsDialog: publicDialog(dialog), note: result.note ? `${result.note}; ${note}` : note };
}

/// Settle a DevTools command, or reject as soon as the page opens a dialog: the
/// command would not answer until the dialog closed.
function whileNoDialog(tabId, promise) {
  let listener;
  const opened = new Promise((_, reject) => {
    listener = (dialog) => reject(dialogOpenedError(tabId, dialog));
    if (!dialogListeners.has(tabId)) dialogListeners.set(tabId, new Set());
    dialogListeners.get(tabId).add(listener);
  });
  return Promise.race([promise, opened]).finally(() => dialogListeners.get(tabId)?.delete(listener));
}

/// The dialog that opens in a tab within `ms`, or null.
function nextDialog(tabId, ms) {
  if (dialogs.has(tabId)) return Promise.resolve(dialogs.get(tabId));
  return whileNoDialog(tabId, sleep(ms).then(() => null)).catch((error) => error.dialog ?? null);
}

/// "12s", "4m", "3h", as the servers word ages elsewhere.
function agoText(ms) {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  if (seconds < 90) return `${seconds}s`;
  if (seconds < 5400) return `${Math.floor(seconds / 60)}m`;
  return `${Math.floor(seconds / 3600)}h`;
}

/// A URL with no query string, fragment or user name and password: those can
/// carry tokens and session ids. A data: URL keeps only its type.
function redactUrl(url) {
  const text = String(url ?? "");
  if (!text) return "";
  if (/^data:/i.test(text)) return `${text.slice(0, Math.min(60, text.search(/[,;]|$/)))},…`;
  try {
    const parsed = new URL(text);
    parsed.username = "";
    parsed.password = "";
    parsed.search = "";
    parsed.hash = "";
    return parsed.href.slice(0, PAGE_PROBLEM_TEXT);
  } catch {
    return text.split(/[?#]/)[0].slice(0, PAGE_PROBLEM_TEXT);
  }
}

/// Message text with the same parts taken out of any URL in it, cut to length.
function redactText(text) {
  const plain = String(text ?? "")
    .replace(/\b([a-z][a-z0-9+.-]*:\/\/)[^\s/?#@"'<>]+@/gi, "$1")
    .replace(/\b((?:https?|wss?|ftp|file|blob):\/\/?[^\s?#"'<>()]*)[?#][^\s"'<>()]*/gi, "$1")
    .replace(/\s+/g, " ")
    .trim();
  return plain.length > PAGE_PROBLEM_TEXT ? `${plain.slice(0, PAGE_PROBLEM_TEXT - 1)}…` : plain;
}

/// Where in a script something happened, as url:line:column.
function scriptPlace(url, line, column) {
  if (!url) return undefined;
  return `${redactUrl(url)}${Number.isInteger(line) ? `:${line + 1}` : ""}${Number.isInteger(column) ? `:${column + 1}` : ""}`;
}

/// One DevTools event as a page problem, or null when it is not one. Only
/// errors are kept: an exception nobody caught, console.error and
/// console.assert, a request that failed, and other errors Chrome logged
/// (blocked content, security). Values are cut down and redacted here, so
/// nothing longer or more revealing is ever stored.
function pageProblem(method, params) {
  if (method === "Runtime.exceptionThrown") {
    const details = params?.exceptionDetails ?? {};
    const first = String(details.exception?.description ?? "").split("\n")[0];
    const prefix = details.text && details.text !== first ? details.text : "";
    const text = [prefix, first].filter(Boolean).join(" ") || "Uncaught exception";
    const frame = details.stackTrace?.callFrames?.[0];
    return {
      kind: "exception", at: params.timestamp, text: redactText(text),
      url: scriptPlace(details.url || frame?.url, details.lineNumber ?? frame?.lineNumber, details.columnNumber ?? frame?.columnNumber),
    };
  }
  if (method === "Runtime.consoleAPICalled") {
    if (params?.type !== "error" && params?.type !== "assert") return null;
    const parts = (params.args ?? []).map((arg) =>
      arg.value !== undefined ? String(arg.value) : String(arg.description ?? arg.unserializableValue ?? arg.type ?? "").split("\n")[0]);
    const frame = params.stackTrace?.callFrames?.[0];
    return {
      kind: `console.${params.type}`, at: params.timestamp,
      text: redactText(parts.join(" ") || (params.type === "assert" ? "Assertion failed" : "")),
      url: scriptPlace(frame?.url, frame?.lineNumber, frame?.columnNumber),
    };
  }
  if (method === "Log.entryAdded") {
    const entry = params?.entry ?? {};
    if (entry.level !== "error") return null;
    if (entry.source === "network") {
      const status = /status of (\d{3})(?: \(([^)]*)\))?/.exec(entry.text ?? "");
      const failure = /(net::ERR_[A-Z0-9_]+)/.exec(entry.text ?? "");
      const text = status ? `HTTP ${status[1]}${status[2] ? ` ${status[2]}` : ""}` : failure ? failure[1] : redactText(entry.text);
      return { kind: "request", at: entry.timestamp, text, url: redactUrl(entry.url) || undefined };
    }
    return { kind: "error", at: entry.timestamp, text: redactText(entry.text), url: redactUrl(entry.url) || undefined };
  }
  return null;
}

/// Keep a problem in a ring buffer: the tab's capture for Log, or the replay a
/// browser_page_errors call is taking for Runtime. A repeat of the entry just
/// before it (a failing poll, an error in an animation frame) is counted, not
/// stored.
function recordProblem(capture, problem) {
  if (!capture || !problem) return;
  const at = Number.isFinite(problem.at) ? problem.at : Date.now();
  const earlier = at < capture.since;
  const last = capture.entries.at(-1);
  if (last && last.kind === problem.kind && last.text === problem.text && last.url === problem.url && Boolean(last.earlier) === earlier) {
    last.repeats = (last.repeats ?? 1) + 1;
    last.at = at;
    return;
  }
  capture.entries.push({ ...problem, at, ...(earlier ? { earlier: true } : {}) });
  if (capture.entries.length > PAGE_PROBLEM_LIMIT) {
    capture.entries.shift();
    capture.dropped += 1;
  }
}

/// Take the exceptions and console errors Chrome holds for the tab's document:
/// Runtime on, its replay into a fresh buffer, Runtime off. Null when it could
/// not be read, with why.
async function replayRuntime(tabId) {
  // A page paused behind a dialog answers no Runtime command.
  if (dialogs.has(tabId)) {
    return { failed: `exceptions and console errors cannot be read while the page waits on JavaScript dialog ${dialogs.get(tabId).id}` };
  }
  const replay = { since: -Infinity, entries: [], dropped: 0 };
  replays.set(tabId, replay);
  try {
    await withDeadline(chrome.debugger.sendCommand({ tabId }, "Runtime.enable"), "Runtime.enable", WATCH_TIMEOUT_MS);
    await sleep(REPLAY_SETTLE_MS);
    return { replay };
  } catch {
    return { failed: "Chrome did not hand over the page's exceptions and console errors (the page did not answer)" };
  } finally {
    if (replays.get(tabId) === replay) replays.delete(tabId);
    await withDeadline(chrome.debugger.sendCommand({ tabId }, "Runtime.disable"), "Runtime.disable", WATCH_TIMEOUT_MS).catch(() => {});
  }
}

/// browser_page_errors: the replayed exceptions and console errors with the
/// failed requests since the agent attached, oldest first, the latest
/// PAGE_PROBLEM_LIMIT of them. Nothing is evaluated in the page.
async function pageProblems(tabId, fresh) {
  const capture = captures.get(tabId) ?? { since: Date.now(), entries: [], dropped: 0 };
  const { replay, failed } = await replayRuntime(tabId);
  const merged = [...capture.entries, ...(replay?.entries ?? [])].sort((a, b) => a.at - b.at);
  const kept = merged.slice(-PAGE_PROBLEM_LIMIT);
  const now = Date.now();
  return {
    tabId,
    since: agoText(now - capture.since),
    ...(fresh ? { fresh: true } : {}),
    ...(failed ? { note: failed } : {}),
    limit: PAGE_PROBLEM_LIMIT,
    dropped: capture.dropped + (replay?.dropped ?? 0) + (merged.length - kept.length),
    entries: kept.map((entry) => ({
      kind: entry.kind, ago: agoText(now - entry.at), text: entry.text,
      ...(entry.url ? { url: entry.url } : {}),
      ...(entry.repeats ? { repeats: entry.repeats } : {}),
      ...(entry.earlier ? { earlier: true } : {}),
    })),
  };
}

chrome.debugger.onEvent.addListener((source, method, params) => {
  const tabId = source.tabId;
  if (tabId === undefined || !attached.has(tabId)) return;
  if (method.startsWith("Target.")) return onTargetEvent(source, method, params);
  // A frame's own session reports nothing else the extension listens for.
  if (source.sessionId) return;
  if (method === "Page.javascriptDialogOpening") {
    const message = String(params?.message ?? "");
    const dialog = {
      id: `d${++dialogCount}`,
      type: String(params?.type ?? "alert"),
      message: message.length > DIALOG_MESSAGE_MAX ? `${message.slice(0, DIALOG_MESSAGE_MAX - 1)}…` : message,
      defaultPrompt: String(params?.defaultPrompt ?? ""),
    };
    dialogs.set(tabId, dialog);
    for (const listener of [...(dialogListeners.get(tabId) ?? [])]) listener(dialog);
    return;
  }
  if (method === "Page.javascriptDialogClosed") {
    // Answered by the agent, by the user in Chrome, or closed by a navigation.
    // What the user typed into a prompt is never kept.
    const dialog = dialogs.get(tabId);
    if (dialog) {
      dialogs.delete(tabId);
      closedDialogs.set(tabId, { ...dialog, accepted: params?.result === true, byAgent: false });
    }
    return;
  }
  if (method.startsWith("Network.")) return recordNetwork(tabId, method, params);
  if (method === "Input.dragIntercepted") return dragWaiters.get(tabId)?.(params?.data);
  // Runtime events only arrive while browser_page_errors or browser_console has Runtime on.
  const replay = replays.get(tabId);
  if (replay?.console && method.startsWith("Runtime.")) {
    const entry = consoleEntry(method, params);
    if (entry) {
      replay.entries.push({ ...entry, at: Number.isFinite(entry.at) ? entry.at : Date.now() });
      if (replay.entries.length > CONSOLE_KEEP) replay.entries.shift();
    }
    return;
  }
  const problem = pageProblem(method, params);
  if (method.startsWith("Runtime.")) recordProblem(replay, problem);
  else recordProblem(captures.get(tabId), problem);
});

/// browser_handle_dialog. `dialogId`, when given, must name the dialog open
/// now, so a dialog that replaced the one the agent read is never answered in
/// its place. Page.handleJavaScriptDialog answers whichever dialog is open, so
/// the check is made right before it; the window between them is one message.
async function handleDialog(tabId, { action, promptText, dialogId }) {
  if (action !== "accept" && action !== "dismiss") throw new Error("action must be accept or dismiss");
  if (promptText !== undefined && typeof promptText !== "string") throw new Error("prompt_text must be a string");
  if (dialogId !== undefined && typeof dialogId !== "string") throw new Error("dialog_id must be a string such as d3");
  const dialog = dialogs.get(tabId);
  if (!dialog) {
    const closed = closedDialogs.get(tabId);
    if (dialogId !== undefined && closed?.id === dialogId) {
      throw new Error(
        `dialog ${dialogId} is no longer open: it was already ${closed.accepted ? "accepted" : "dismissed"}` +
          (closed.byAgent ? " by the agent" : " (by the user in Chrome, or the page moved on)") + ". Nothing was answered",
      );
    }
    throw new Error(
      `tab ${tabId} has no JavaScript dialog open, so nothing was answered. browser_snapshot shows one when it is ` +
        "open; a dialog that opened before the agent attached to the tab cannot be seen or answered by it",
    );
  }
  if (dialogId !== undefined && dialogId !== dialog.id) {
    throw new Error(
      `dialog ${dialogId} is no longer open; tab ${tabId} now shows ${dialogLabel(dialog)}. Nothing was answered: ` +
        `read it, then call again with dialog_id=${dialog.id}`,
    );
  }
  if (promptText !== undefined && (dialog.type !== "prompt" || action !== "accept")) {
    throw new Error(
      `prompt_text only applies when accepting a prompt dialog; ${dialog.id} is ${/^[aeiou]/.test(dialog.type) ? "an" : "a"} ${dialog.type} dialog`,
    );
  }
  // Accepting a prompt without text submits what it already holds, as OK does.
  const text = dialog.type === "prompt" && action === "accept" ? (promptText ?? dialog.defaultPrompt) : undefined;
  try {
    await withDeadline(
      chrome.debugger.sendCommand({ tabId }, "Page.handleJavaScriptDialog", {
        accept: action === "accept", ...(text !== undefined ? { promptText: text } : {}),
      }),
      "Page.handleJavaScriptDialog",
    );
  } catch (error) {
    if (!/no dialog is showing/i.test(error?.message ?? "")) throw error;
    if (dialogs.get(tabId) === dialog) dialogs.delete(tabId);
    throw new Error(`dialog ${dialog.id} closed before it could be answered (the user answered it, or the page moved on). Nothing was answered`);
  }
  if (dialogs.get(tabId) === dialog) dialogs.delete(tabId);
  closedDialogs.set(tabId, { ...dialog, accepted: action === "accept", byAgent: true });
  // Pages often open the next dialog at once (an alert after a confirm). Say so,
  // so the agent does not act on a page that is still paused.
  const next = await nextDialog(tabId, 250);
  return {
    tabId, action, dialog: publicDialog(dialog),
    ...(text !== undefined ? (promptText !== undefined ? { promptChars: promptText.length } : { promptDefault: true }) : {}),
    ...(next ? { next: publicDialog(next) } : {}),
  };
}

/// Let go of a tab's debugger session, clearing Chrome's "is debugging this
/// browser" banner. Safe to call for a tab that was never attached.
async function detachTab(tabId) {
  forgetPage(tabId);
  forgetFrames(tabId);
  if (!attached.has(tabId)) return;
  attached.delete(tabId);
  try {
    await chrome.debugger.detach({ tabId });
  } catch {
    // Tab gone, or Chrome already tore the session down.
  }
}

// The native host gives up on a call after its own timeout, but that does not
// cancel Chrome's request. A DevTools command that never answers (a renderer
// stuck in a site's handler, a tab Chrome froze under memory pressure) would
// hold this task's queue for good, and every later call for it would time out
// too (#52). Bound each command here, so the queue moves on. Nothing is replayed.
const DEBUGGER_TIMEOUT_MS = 6000;
// Chrome stops a synchronous page evaluation at this limit, so neither an
// injected script nor a page handler it set off can run on for ever.
const EVALUATE_TIMEOUT_MS = 4000;

function withDeadline(promise, what, ms = DEBUGGER_TIMEOUT_MS) {
  let timer;
  const expired = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what} timed out`)), ms);
  });
  return Promise.race([promise, expired]).finally(() => clearTimeout(timer));
}

/// One DevTools command for a tab, or with `session` for one of its frames
/// from another site (see "frames"). `deadlineMs` replaces the usual limit on
/// the command itself.
async function send(tabId, method, params = {}, session = undefined, deadlineMs = DEBUGGER_TIMEOUT_MS) {
  try {
    await withDeadline(attach(tabId), "attaching to the tab");
    // A page paused behind a dialog answers nothing; say so at once instead of
    // after the deadline, and stop waiting the moment one opens.
    const pending = dialogs.get(tabId);
    if (pending) throw dialogPendingError(tabId, pending);
    const bounded = method === "Runtime.evaluate" ? { timeout: EVALUATE_TIMEOUT_MS, ...params } : params;
    return await withDeadline(whileNoDialog(tabId, chrome.debugger.sendCommand(debuggee(tabId, session), method, bounded)), method, deadlineMs);
  } catch (error) {
    if (error?.dialog) throw error;
    const message = error?.message || "";
    const stopped = /Execution was terminated/.test(message);
    if (!stopped && !/timed out$/.test(message)) throw error;
    // Chrome's own view of the tab often still answers when its page does not.
    // Read it only: never activate, reload or discard a tab that may hold a draft.
    const tab = await withDeadline(chrome.tabs.get(tabId), "tab lookup").catch(() => null);
    const state = tab
      ? ` (Chrome reports the tab ${tab.discarded ? "discarded" : tab.frozen ? "frozen" : tab.status || "open"})`
      : "";
    const what = stopped
      ? `${method} was stopped: the page was still busy after ${EVALUATE_TIMEOUT_MS / 1000} s`
      : `${message}: the page did not answer within ${DEBUGGER_TIMEOUT_MS / 1000} s`;
    throw new Error(
      `${what}${state}. ` +
        "Whether the action took effect is unknown, so it was not retried: look at the page " +
        "before doing it again (browser_screenshot still takes a frame while the page does not answer; " +
        "browser_snapshot and browser_read need it to answer). Many open tabs can starve " +
        "Chrome of memory; close finished ones. A JavaScript dialog that opened before the agent attached " +
        "to the tab also pauses the page without being reported; only the user can answer it in Chrome.",
    );
  }
}

/** Shared by snapshots and explicit readiness checks, serialized into the page. */
/// With `why === true` it returns why the element is hidden instead ("" when
/// it is visible), for snapshots that find nothing to say what they left out.
/// `seen` ([new Map(), new Map()]) remembers what the walk found at each
/// ancestor, so checking a whole page does not walk the same ones for every
/// element. Only for calls within one synchronous pass: it is never refreshed.
function isElementVisibleInPage(el, why, seen) {
  const walked = [];
  const remember = (reason) => { for (const [known, node] of walked.splice(0)) known.set(node, reason); };
  const hidden = (reason) => {
    remember(reason);
    return why === true ? reason : false;
  };
  const r = el.getBoundingClientRect();
  if (r.width < 2 || r.height < 2) return hidden("no size");
  // Styled labels often use transparent native controls as real hit targets.
  // Do not extend this exception to containers: a faded-out dialog is not ready.
  const transparentControl = el.matches('input,button,select,textarea');
  // An element fading in starts at opacity 0. Chrome does not advance
  // animations in a tab it is not showing, so a menu opened in a background
  // tab stays at its first frame for as long as the agent works there (#53).
  // It counts as shown; one fading out (ending at 0) does not. Keyframes that
  // stop short of the end (`from { opacity: 0 }`) end at the element's own
  // opacity.
  const fadingIn = (node) => (node.getAnimations?.() || []).some((animation) => {
    if (animation.playState !== "running" && !animation.pending) return false;
    const frames = (animation.effect?.getKeyframes?.() || []).filter((frame) => "opacity" in frame);
    const last = frames[frames.length - 1];
    return !!last && ((last.computedOffset ?? last.offset ?? 1) < 1 || Number(last.opacity) > 0);
  });
  let escapedInert = false;
  // Walk the flat tree (slot, then shadow host), so a hidden host or a hidden
  // slot hides the shadow content and slotted children it renders.
  for (let node = el; node; node = node.assignedSlot || node.parentElement || node.parentNode?.host || null) {
    // `el` itself is not remembered: a transparent control is judged
    // differently as the target than as an ancestor.
    if (seen && node !== el) {
      const known = seen[escapedInert ? 1 : 0];
      const reason = known.get(node);
      if (reason) return hidden(reason);
      if (reason === "") break;
      walked.push([known, node]);
    }
    if (node.hidden) return hidden("hidden");
    if (node.getAttribute("aria-hidden")?.toLowerCase() === "true") return hidden("aria-hidden");
    if (node.inert && !escapedInert) return hidden("inert");
    // Native showModal() escapes ancestor inertness, not its own inert subtrees.
    if (node.matches("dialog:modal")) escapedInert = true;
    const style = getComputedStyle(node);
    if (style.display === "none") return hidden("display: none");
    if (style.contentVisibility === "hidden") return hidden("content-visibility: hidden");
    if (Number(style.opacity) === 0 && (node !== el || !transparentControl) && !fadingIn(node)) return hidden("opacity 0");
  }
  remember("");
  const style = getComputedStyle(el);
  if (style.visibility === "hidden" || style.visibility === "collapse") return hidden("visibility: hidden");
  return why === true ? "" : true;
}

/**
 * DOM lookups that reach into open shadow roots, serialized into the page.
 * Sites render dialogs inside web components (LinkedIn's invitation dialog
 * lives in the shadow root of `#interop-outlet`), where document-level
 * queries, `contains` and hit tests stop at the host. Closed shadow roots and
 * child frames stay out of reach, so results count the visible frames they
 * could not search.
 */
function pageDomInPage() {
  // Matches in a document, shadow root or element, then in every open shadow
  // root inside it, nested ones included.
  const queryAll = (root, selector) => {
    const out = [...root.querySelectorAll(selector)];
    const visit = (scope) => {
      for (const el of scope.querySelectorAll("*")) {
        if (!el.shadowRoot) continue;
        out.push(...el.shadowRoot.querySelectorAll(selector));
        visit(el.shadowRoot);
      }
    };
    if (root.shadowRoot) {
      out.push(...root.shadowRoot.querySelectorAll(selector));
      visit(root.shadowRoot);
    }
    visit(root);
    return out;
  };
  const parent = (node) => node.assignedSlot || node.parentElement || node.parentNode?.host || null;
  // Whether `node` renders inside `ancestor`, across shadow boundaries and slots.
  const contains = (ancestor, node) => {
    if (!ancestor || !node) return false;
    if (ancestor.contains(node)) return true;
    for (let at = parent(node); at; at = parent(at)) if (at === ancestor) return true;
    return false;
  };
  // Everything painted at a point, topmost first, with each shadow host's
  // own painted content ahead of the host itself.
  const stack = (x, y) => {
    const expand = (root) => {
      const out = [];
      for (const el of root.elementsFromPoint(x, y) || []) {
        if (root !== document && el.getRootNode() !== root) continue;
        if (el.shadowRoot && el.shadowRoot !== root) out.push(...expand(el.shadowRoot));
        out.push(el);
      }
      return out;
    };
    return expand(document);
  };
  // The element a press at a point would land on, not its shadow host.
  const hit = (x, y) => {
    let at = document.elementFromPoint(x, y);
    while (at?.shadowRoot) {
      const inner = at.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === at || inner.getRootNode() !== at.shadowRoot) break;
      at = inner;
    }
    return at;
  };
  const byIndex = (index) => queryAll(document, '[data-cu-idx="' + index + '"]')[0] || null;
  const byId = (from, id) => from.getRootNode().getElementById?.(id) || document.getElementById(id);
  return { queryAll, parent, contains, stack, hit, byIndex, byId };
}

/**
 * What a person reads as a control's name, serialized into the page. A
 * checkbox's value is "on" for every checkbox on the page, so it must never
 * stand in for the name: a list of permissions all labelled "on" is how an
 * agent ticked Admin when it meant another box. In order: aria-label,
 * aria-labelledby, an associated <label>, then the nearest wrapper with text
 * that holds no other control (custom checkbox components such as Angular
 * Material's put the text beside the input, not in a label). `seen` (a Map)
 * remembers each wrapper's text and controls within one synchronous pass, for
 * a grid of controls that all share one.
 */
function controlLabelInPage(el, dom, wrappers = true, seen = new Map()) {
  const clean = (text) => String(text || "").replace(/\s+/g, " ").trim();
  const aria = clean(el.getAttribute("aria-label"));
  if (aria) return aria;
  const ids = clean(el.getAttribute("aria-labelledby"));
  if (ids) {
    const text = clean(ids.split(" ").map((id) => dom.byId(el, id)?.innerText || "").join(" "));
    if (text) return text;
  }
  for (const label of el.labels || []) {
    const text = clean(label.innerText);
    if (text) return text;
  }
  if (!wrappers) return "";
  const controls = "input:not([type=hidden]),button,select,textarea,a[href],[role=checkbox],[role=radio],[role=switch],[role=button]";
  for (let at = dom.parent(el), steps = 0; at instanceof Element && steps < 5; at = dom.parent(at), steps++) {
    if (at === document.body || at === document.documentElement) break;
    if (!seen.has(at)) seen.set(at, { text: clean(at.innerText) });
    const wrapper = seen.get(at);
    if (!wrapper.text) continue;
    wrapper.controls ??= dom.queryAll(at, controls);
    return wrapper.controls.some((other) => other !== el && !el.contains(other)) ? "" : wrapper.text;
  }
  return clean(el.getAttribute("title"));
}

/** Whether a control is checked, selected or disabled, as words: "checked, disabled". */
function controlStateInPage(el) {
  const parts = [];
  const role = (el.getAttribute("role") || "").toLowerCase();
  if (el.tagName === "INPUT" && (el.type === "checkbox" || el.type === "radio")) {
    parts.push(el.indeterminate ? "mixed" : el.checked ? "checked" : "unchecked");
  } else if (/^(checkbox|radio|switch|menuitemcheckbox|menuitemradio)$/.test(role)) {
    const checked = (el.getAttribute("aria-checked") || "").toLowerCase();
    parts.push(checked === "true" ? "checked" : checked === "mixed" ? "mixed" : "unchecked");
  } else if (/^(tab|option|treeitem|row|gridcell)$/.test(role) && el.getAttribute("aria-selected") === "true") {
    parts.push("selected");
  }
  if (el.getAttribute("aria-expanded") === "true" && el.matches("[aria-haspopup],[role=combobox],button,summary")) {
    parts.push("expanded");
  }
  // A file input says how many files it holds, so a staged upload shows.
  const files = el.tagName === "INPUT" && el.type === "file" ? el.files?.length || 0 : 0;
  if (files) parts.push(files === 1 ? "1 file" : `${files} files`);
  // A native select says what it holds, so browser_select_option can be checked
  // and an agent does not open it to find out.
  if (el.tagName === "SELECT") {
    const shown = (option) => String(option.label || option.text || "").replace(/\s+/g, " ").trim().slice(0, 40);
    const chosen = [...el.selectedOptions].map((option) => `"${shown(option)}"`);
    const count = el.options.length;
    const list = chosen.length > 3 ? `${chosen.slice(0, 3).join(", ")} and ${chosen.length - 3} more` : chosen.join(", ");
    parts.push(`${list || "nothing"} selected of ${count === 1 ? "1 option" : `${count} options`}`);
  }
  if (el.matches(":disabled") || el.getAttribute("aria-disabled") === "true") parts.push("disabled");
  return parts.join(", ");
}

/**
 * A file input the page hides itself (display: none, no size, transparent),
 * as sites do behind a styled "Upload" button that opens it from script. It
 * is still what browser_upload_file attaches files to, so a snapshot lists it
 * while the content around it is shown: nothing between it and its nearest
 * sized ancestor hides it on purpose, and that ancestor is visible.
 */
function hiddenFileInputInPage(el, dom, visible) {
  if (el.tagName !== "INPUT" || el.type !== "file" || el.matches(":disabled")) return false;
  for (let at = dom.parent(el); at instanceof Element; at = dom.parent(at)) {
    if (at.hidden || at.inert || at.getAttribute("aria-hidden")?.toLowerCase() === "true") return false;
    if (getComputedStyle(at).display === "none") return false;
    const r = at.getBoundingClientRect();
    if (r.width >= 2 && r.height >= 2) return visible(at);
  }
  return false;
}

/// A compact outline of the interactive elements on the page, with ids the
/// agent can click. Mirrors the accessibility-tree tools on the desktop side.
const SNAPSHOT_JS = `((options = {}) => {
  const offset = options.offset ?? 0;
  const limit = options.limit ?? 250;
  // A frame's elements are numbered after the page's (and earlier frames'),
  // so every index in one snapshot names one element.
  const base = options.base ?? 0;
  // A search asks for far more than one page of elements. Naming them stops
  // after budgetMs, once a full page is named, and the caller asks for the rest.
  const stopAt = options.budgetMs ? Date.now() + options.budgetMs : Infinity;
  let cut = false;
  const out = [];
  // Every spelling that makes an element editable (contenteditable="",
  // "true", "plaintext-only"), not just "true": an inline title editor that
  // is a bare span is still the place to type (#72).
  const sel = 'a,button,input,textarea,select,cfc-select,mat-option,[role=button],[role=link],[role=textbox],[role=combobox],[role=listbox],[role=option],[role=menu],[role=menuitem],[aria-haspopup],[contenteditable]:not([contenteditable=false i]),summary,' +
    '[role=tab],[role=checkbox],[role=radio],[role=switch],[role=treeitem],[role=menuitemcheckbox],[role=menuitemradio]';
  // Table and grid rows are listed too, so a row in a list of users or orders
  // can be found by its text and clicked. Rows built from custom elements
  // (Angular Material, Play Console) carry role=row, plain tables have tr.
  const rowSel = 'tr,[role=row]';
  // A cell is listed only when it is a click target of its own: in an ARIA
  // grid every cell has role=gridcell, and listing them all would bury the
  // page's controls.
  const cellSel = 'td,th,[role=gridcell],[role=cell],[role=rowheader],[role=columnheader]';
  // Pages also make plain elements clickable with a handler and a pointer
  // cursor: a custom-element row, a card, a list entry. The outermost element
  // showing the pointer is the target (the cursor is inherited by everything
  // inside it), and only when it has text to be found by.
  const pointer = (el) => {
    if (getComputedStyle(el).cursor !== 'pointer') return false;
    const up = dom.parent(el);
    return !(up instanceof Element) || getComputedStyle(up).cursor !== 'pointer';
  };
  // Something inside a listed control (the label span of a button) is that
  // control's target already.
  const inControl = (el) => {
    for (let at = dom.parent(el); at instanceof Element; at = dom.parent(at)) if (at.matches(sel)) return true;
    return false;
  };
  // Nor is a wrapper around one (a checkbox component's host, a label): the
  // control inside is the target, and listing both shifted every index after
  // it the moment the wrapper's pointer cursor appeared.
  const holdsControl = (el) => dom.queryAll(el, sel).length > 0;
  const plainTarget = (el) => (el.hasAttribute('onclick') || pointer(el)) && !inControl(el) && !holdsControl(el);
  const listed = (el) => {
    if (el.matches(sel + ',' + rowSel + ',iframe,frame')) return true;
    if (el === document.body || el === document.documentElement) return false;
    if (el.matches(cellSel)) return (el.tabIndex >= 0 && el.hasAttribute('tabindex')) || plainTarget(el);
    return plainTarget(el);
  };
  const kindOf = (el) => {
    if (el.matches(sel + ',iframe,frame')) return null;
    if (el.matches(rowSel)) return 'row';
    if (el.matches(cellSel)) return 'cell';
    return 'clickable';
  };
  let i = 0;
  const dom = (${pageDomInPage.toString()})();
  // Clear the previous snapshot's indices first. An element hidden since then
  // would otherwise keep its old number, and querySelector, which returns the
  // first match, could send a click or a credential fill to it instead.
  for (const old of dom.queryAll(document, '[data-cu-idx]')) old.removeAttribute('data-cu-idx');
  for (const old of dom.queryAll(document, '[data-cu-frame]')) old.removeAttribute('data-cu-frame');
  // Accessibility-hidden/inert ancestors are not actionable. Do not use viewport
  // intersection here: indexed click scrolls reachable offscreen controls into view.
  const isVisible = ${isElementVisibleInPage.toString()};
  const seen = [new Map(), new Map()];
  const visible = (el, why) => isVisible(el, why, seen);
  const labelOf = ${controlLabelInPage.toString()};
  const wrappers = new Map();
  const stateOf = ${controlStateInPage.toString()};
  const hiddenFileInput = ${hiddenFileInputInPage.toString()};
  // Native modal dialogs live in Chrome's top layer, above ordinary z-indexes.
  // For custom dialogs, use paint order at their visible centre, not DOM order
  // or raw z-index (which is only meaningful inside a stacking context).
  // Modeless native dialogs and explicit aria-modal=false keep page controls.
  // Component libraries often build a dialog with no dialog role at all, as
  // a custom element named for it (Fathom's <ui-dialog>, #71). Those count as
  // implicit dialogs, held to the same test below: painted on top at the
  // page's centre, or inside a backdrop that is.
  const roleDialogs = dom.queryAll(document, 'dialog:modal,[role=dialog]:not([aria-modal=false i]),[role=alertdialog]:not([aria-modal=false i]),[aria-modal=true i]');
  const namedDialogs = dom.queryAll(document, '*').filter((el) => /-(dialog|modal)$/.test(el.localName) &&
    !el.matches('[aria-modal=false i]') && !roleDialogs.includes(el));
  // Where a dialog is drawn. Fluent UI (Microsoft's sites) puts role=dialog
  // on a wrapper with no height and draws the modal in a position: fixed
  // child, so the dialog's own box is empty while its content fills the
  // window (#80). Such a dialog is measured, and judged visible, by its first
  // descendant that has a size.
  const drawn = new Map();
  const drawnOf = (dialog) => {
    if (drawn.has(dialog)) return drawn.get(dialog);
    let at = { el: dialog, r: dialog.getBoundingClientRect() };
    if (at.r.width < 2 || at.r.height < 2) {
      for (const inner of dom.queryAll(dialog, '*')) {
        const r = inner.getBoundingClientRect();
        if (r.width >= 2 && r.height >= 2) { at = { el: inner, r }; break; }
      }
    }
    drawn.set(dialog, at);
    return at;
  };
  const dialogs = [...roleDialogs, ...namedDialogs].filter((dialog) => {
    if (!visible(drawnOf(dialog).el)) return false;
    if (dialog.matches('dialog:modal,[aria-modal=true i]')) return true;
    // An implicit ARIA dialog is not automatically modal. Preserve full-page
    // overlays, but never let a corner widget or bottom banner hide the page.
    const x = innerWidth / 2, y = innerHeight / 2;
    const r = drawnOf(dialog).r;
    const painted = dom.stack(x, y);
    if (x >= r.left && x < r.right && y >= r.top && y < r.bottom &&
        (!painted.length || dom.contains(dialog, painted[0]))) return true;
    // A dialog placed near the top of a blocking backdrop does not cover the
    // centre, but the backdrop does: a fixed, full-viewport ancestor that is
    // painted on top there. A modeless chat widget in a corner has none.
    if (!painted.length) return false;
    for (let node = dom.parent(dialog); node && node !== document.body && node !== document.documentElement; node = dom.parent(node)) {
      const box = node.getBoundingClientRect();
      const style = getComputedStyle(node);
      if (style.position !== 'fixed' || style.pointerEvents === 'none' || box.left > 1 || box.top > 1 ||
          box.right < innerWidth - 1 || box.bottom < innerHeight - 1) continue;
      if (dom.contains(node, painted[0])) return true;
    }
    return false;
  });
  const native = dialogs.filter((dialog) => dialog.matches(':modal'));
  // Keep nested custom dialogs inside the native top layer eligible too.
  const candidates = dialogs.filter((dialog) => !native.length || native.some((layer) => dom.contains(layer, dialog))).reverse();
  let modal = null;
  for (const candidate of candidates) {
    const r = drawnOf(candidate).r;
    const left = Math.max(0, r.left), right = Math.min(innerWidth, r.right);
    const top = Math.max(0, r.top), bottom = Math.min(innerHeight, r.bottom);
    if (left >= right || top >= bottom) continue;
    const painted = dom.stack((left + right) / 2, (top + bottom) / 2);
    // The first dialog in the hit-test stack wins, including nested dialogs.
    for (const hit of painted) {
      const owner = candidates.find((dialog) => dom.contains(dialog, hit));
      if (owner) { modal = owner; break; }
    }
    if (modal) break;
  }
  // A background tab can lack a hit-test stack. Keep its visible dialog usable
  // rather than falling back to the background document and losing it again.
  if (!modal) modal = candidates.find((dialog) => {
    const r = drawnOf(dialog).r;
    return r.right > 0 && r.bottom > 0 && r.left < innerWidth && r.top < innerHeight;
  }) || null;
  // A select, combobox or menu inside the modal often renders its options in a
  // portal at the end of <body>, outside the dialog. Those stay in scope: roots
  // the modal's controls point at (aria-controls/aria-owns), open popovers, and
  // any control painted on top of the modal: inside the modal's rectangle, and
  // the topmost element at its own centre.
  // The dialog's name, so a snapshot scoped to it says which one it is:
  // its ARIA name, or its first heading.
  let dialogName = '';
  if (modal) {
    const heading = dom.queryAll(modal, 'h1,h2,h3,h4,h5,h6,[role=heading]').find((h) => visible(h) && (h.innerText || '').trim());
    dialogName = (labelOf(modal, dom, false) || heading?.innerText || '').replace(/\\s+/g, ' ').trim().slice(0, 90);
  }
  const floating = [];
  if (modal) {
    for (const owner of dom.queryAll(modal, '[aria-controls],[aria-owns]')) {
      const ids = ((owner.getAttribute('aria-controls') || '') + ' ' + (owner.getAttribute('aria-owns') || '')).split(/\\s+/);
      for (const id of ids) {
        const root = id && dom.byId(owner, id);
        if (root && !dom.contains(modal, root)) floating.push(root);
      }
    }
    try {
      for (const pop of dom.queryAll(document, ':popover-open')) {
        if (!dom.contains(modal, pop) && !dom.contains(pop, modal)) floating.push(pop);
      }
    } catch {}
  }
  const bounds = modal ? drawnOf(modal).r : null;
  const inScope = (el) => {
    if (!modal || dom.contains(modal, el)) return true;
    if (floating.some((root) => dom.contains(root, el))) return true;
    const r = el.getBoundingClientRect();
    const x = r.left + r.width / 2, y = r.top + r.height / 2;
    if (x < Math.max(0, bounds.left) || y < Math.max(0, bounds.top) ||
        x >= Math.min(innerWidth, bounds.right) || y >= Math.min(innerHeight, bounds.bottom)) return false;
    const hit = dom.hit(x, y);
    return !!hit && (hit === el || dom.contains(el, hit));
  };
  let frames = 0;
  let framed = 0;
  // Rows and cells are labelled cell by cell, so "Ana | Admin | Active" reads
  // as one row rather than run-together text.
  const cellText = (el) => (el.innerText || '').split(/[\\t\\n]+/).map((part) => part.replace(/\\s+/g, ' ').trim()).filter(Boolean).join(' | ');
  // A control drawn only as a picture has no text, so it is named by what
  // the picture says it is: an image's alt, an SVG's <title>, or a label or
  // title inside it. Bing's sign-in cards are a brand logo and nothing else,
  // and without this they were dropped as empty (#80).
  const pictureName = (el) => {
    let looked = 0;
    for (const inner of dom.queryAll(el, 'img[alt],svg title,[aria-label],[title]')) {
      if (++looked > 20) break;
      const shown = inner.localName === 'title' ? inner.closest('svg') : inner;
      if (!shown || !visible(shown)) continue;
      const name = (inner.localName === 'title' ? inner.textContent
        : inner.getAttribute('aria-label') || inner.getAttribute('alt') || inner.getAttribute('title') || '').replace(/\\s+/g, ' ').trim();
      if (name) return name;
    }
    return '';
  };
  for (const el of dom.queryAll(document, '*')) {
    if (!listed(el) || !inScope(el) || !(visible(el) || hiddenFileInput(el, dom, visible))) continue;
    const kind = kindOf(el);
    // Rows, cells and plain click targets are only worth listing by a name:
    // an empty spacer row or a wrapper with nothing in it is noise.
    const picture = kind === 'clickable' && !(el.getAttribute('aria-label') || '').trim() && !(el.innerText || '').trim()
      ? (el.getAttribute('title') || '').trim() || pictureName(el) : '';
    if (kind && !(el.getAttribute('aria-label') || '').trim() && !(el.innerText || '').trim() && !picture) continue;
    // A frame's controls are its own document's, searched separately. Mark
    // the frames in scope so that search knows which to enter (one behind
    // this page's dialog is not), and count the ones big enough to hold a
    // form, not tracking pixels or ads.
    if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') {
      el.setAttribute('data-cu-frame', '');
      framed++;
      const r = el.getBoundingClientRect();
      if (r.width >= 100 && r.height >= 40) frames++;
      continue;
    }
    const index = base + i++;
    // Tag the full selected scope so indices stay global and earlier pages remain
    // actionable when paging an unchanged UI. Only label/serialize this page.
    el.setAttribute('data-cu-idx', String(index));
    if (index < offset || index >= offset + limit || cut) continue;
    if (stopAt !== Infinity && out.length >= 250 && Date.now() > stopAt) {
      cut = true;
      continue;
    }
    const r = el.getBoundingClientRect();
    // A password field's value is the secret itself: never let it reach the
    // model as a label (browser_request_credentials fills these instead).
    const secret = el.tagName === 'INPUT' && el.type === 'password';
    // A checkbox or radio is named by its label, never its value ("on").
    const toggle = (el.tagName === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) ||
      /^(checkbox|radio|switch|menuitemcheckbox|menuitemradio)$/i.test(el.getAttribute('role') || '');
    const field = el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT';
    const label = kind === 'row' || kind === 'cell'
      ? (el.getAttribute('aria-label') || cellText(el)).replace(/\\s+/g, ' ').trim().slice(0, 160)
      : toggle
      ? labelOf(el, dom, true, wrappers).slice(0, 90)
      : (el.getAttribute('aria-label') || (field ? labelOf(el, dom, false) : '') || el.innerText || (secret ? '' : el.value) ||
         el.getAttribute('title') || el.getAttribute('placeholder') || picture || (field ? '' : pictureName(el)))
        .replace(/\\s+/g, ' ').trim().slice(0, 90);
    const state = stateOf(el);
    // Text the page lets the user edit in place reads as a plain span or div
    // otherwise, and an agent then clicks it expecting an editor to open (#72).
    const type = el.tagName === 'INPUT' && el.type && el.type !== 'text' ? '[' + el.type + ']'
      : !field && el.isContentEditable ? '[editable]' : '';
    out.push({
      i: index,
      tag: kind === 'row' || kind === 'cell' ? kind : el.tagName.toLowerCase() + (kind === 'clickable' ? '[clickable]' : type),
      label,
      ...(state ? { state } : {}),
      x: Math.round(r.left + r.width / 2),
      y: Math.round(r.top + r.height / 2),
      inView: r.top >= 0 && r.bottom <= innerHeight && r.left >= 0 && r.right <= innerWidth,
    });
  }
  // Nothing listed while the page has controls reads as an empty page. Say
  // what kept them out instead, by count; never their text.
  let empty = null;
  if (i === 0) {
    const reasons = {};
    let skipped = 0;
    for (const el of dom.queryAll(document, sel)) {
      const reason = !inScope(el) ? 'behind the dialog' : visible(el, true);
      if (!reason) continue;
      skipped++;
      reasons[reason] = (reasons[reason] || 0) + 1;
    }
    if (skipped) {
      const parts = Object.entries(reasons).sort((a, b) => b[1] - a[1]).map(([reason, n]) => n + ' ' + reason);
      empty = 'no control is listed, but the page has ' + skipped + ' that ' + (skipped === 1 ? 'is' : 'are') +
        ' not shown (' + parts.join(', ') + '). A menu or dialog that is still opening, or one that hides the ' +
        'rest of the page from assistive tech, can do this: wait_for_selector, snapshot again, or use browser_read for its text';
    }
  }
  const end = Math.min(base + i, offset + out.length);
  return { title: document.title, url: location.href, elements: out, ...(empty ? { empty } : {}),
    shown: document.visibilityState === 'visible',
    scope: modal ? 'modal' : 'page', ...(dialogName ? { dialog: dialogName } : {}), total: i, offset, limit, frames, framed,
    truncated: end < i, nextOffset: end < i ? end : null, ...(cut ? { cut } : {}) };
})()`;

async function snapshot(tabId, { offset = 0, limit = 250, access, search = false } = {}) {
  if (!Number.isSafeInteger(offset) || offset < 0 || offset > 2147483647) throw new Error("offset must be an integer from 0 to 2147483647");
  if (!search && (!Number.isSafeInteger(limit) || limit < 1 || limit > 250)) throw new Error("limit must be an integer from 1 to 250");
  // Set once a document ran out of time to name its elements: frames after it
  // are still numbered, but list nothing, so the elements stay one unbroken run.
  let cut = false;
  const take = async (frame, base) => {
    const options = { offset, limit: cut ? 0 : limit, base, ...(search ? { budgetMs: SEARCH_BUDGET_MS } : {}) };
    const res = await evaluateIn(tabId, frame, {
      expression: SNAPSHOT_JS.slice(0, -2) + `(${JSON.stringify(options)})`,
      returnByValue: true,
    });
    if (res?.exceptionDetails) throw new Error(res.exceptionDetails.text || "evaluate failed");
    const value = res.result.value;
    if (value?.cut) {
      cut = true;
      delete value.cut;
    }
    return value;
  };
  try {
    let value = await take(undefined, 0);
    // Nothing listed on a page Chrome is not drawing: ask once more for it to
    // be shown and look again, and if it still is not, say so (#63).
    if (value?.shown === false && value.total === 0) {
      if (await redraw(tabId)) value = await take(undefined, 0);
      if (value?.shown === false && value.total === 0) value.empty = NOT_DRAWN_NOTE;
    }
    return await withFrames(tabId, value, take, offset, limit, access);
  } catch (error) {
    if (!error?.dialog) throw error;
    return dialogSnapshot(tabId, error.dialog, offset, limit);
  }
}

/**
 * Add the page's frames to its snapshot: each shown, in-scope frame's
 * elements, numbered after everything before it, placed at page coordinates
 * and tagged with the frame's name. `frames` becomes the number of frames
 * that could not be searched, and `framesSearched` the number that were.
 */
async function withFrames(tabId, page, take, offset, limit, access) {
  const ranges = [{ start: 0, end: page.total, frame: { main: true } }];
  frameIndexes.set(tabId, ranges);
  // `framed` counts the shown frames the page marked; none means nothing to search.
  if (!page.framed) {
    delete page.framed;
    return page;
  }
  let frames;
  try {
    frames = await placedFrames(tabId, { scoped: true });
  } catch {
    return page;
  }
  let total = page.total;
  let searched = 0;
  let blocked = 0;
  // `page.frames` counts the page's own big frames; each of those searched
  // comes off it, and any other frame that could not be read is added.
  let unsearched = page.frames || 0;
  const big = (frame) => frame.depth === 1 && frame.outer && frame.outer.width >= 100 && frame.outer.height >= 40;
  const elements = [...page.elements];
  for (const frame of frames) {
    if (frame.main || (!frame.reachable && !frame.unknown)) continue;
    // The user's site rules hold inside frames too.
    if (!frameAllowed(access, frame.url)) {
      blocked++;
      if (!big(frame)) unsearched++;
      continue;
    }
    let value = null;
    if (frame.reachable) {
      try {
        value = await take(frame, total);
      } catch {
        value = null;
      }
    }
    if (!value) {
      if (!big(frame)) unsearched++;
      continue;
    }
    searched++;
    if (big(frame)) unsearched = Math.max(0, unsearched - 1);
    const name = frameName(frame, value.title);
    frame.name = name;
    ranges.push({ start: total, end: total + value.total, frame });
    total += value.total;
    for (const element of value.elements) {
      const x = element.x + frame.offset.x;
      const y = element.y + frame.offset.y;
      const clip = frame.clip;
      const inClip = !clip || (x >= clip.left && x < clip.right && y >= clip.top && y < clip.bottom);
      elements.push({ ...element, x: Math.round(x), y: Math.round(y), inView: element.inView && inClip, frame: name });
    }
  }
  const end = Math.min(total, offset + elements.length);
  delete page.framed;
  const merged = {
    ...page,
    elements,
    total,
    truncated: end < total,
    nextOffset: end < total ? end : null,
    frames: unsearched,
    ...(searched ? { framesSearched: searched } : {}),
    ...(blocked ? { framesBlocked: blocked } : {}),
  };
  // "Nothing is listed" was about the page alone; a frame listed something.
  if (total > 0) delete merged.empty;
  return merged;
}

/// Whether the tab has any frame at all, without placing them.
async function hasChildFrames(tabId) {
  if (childSessions.get(tabId)?.size) return true;
  try {
    const tree = await send(tabId, "Page.getFrameTree");
    return (tree?.frameTree?.childFrames?.length ?? 0) > 0;
  } catch {
    return false;
  }
}

/// A snapshot of a page paused behind a JavaScript dialog: the dialog is the
/// one thing on it that can be acted on, and nothing in the page can be read.
/// Title and URL come from Chrome's view of the tab, which still answers.
async function dialogSnapshot(tabId, dialog, offset, limit) {
  const tab = await withDeadline(chrome.tabs.get(tabId), "tab lookup").catch(() => ({}));
  return {
    title: tab.title ?? "", url: tab.url ?? "", elements: [], total: 0, offset, limit,
    scope: "page", frames: 0, truncated: false, nextOffset: null,
    jsDialog: publicDialog(dialog),
    empty: `nothing is listed while the page waits on its JavaScript ${dialog.type} dialog (${dialog.id}); answer it with browser_handle_dialog`,
  };
}

async function clickAt(tabId, x, y, how = clickHow({})) {
  // Show the same agent pointer the desktop overlay uses, painted into the page.
  const cursor = await paintCursor(tabId, x, y);
  // A hover first, then press/release carrying the button bitmask. Single-page
  // apps route clicks through pointer/hover handlers, and without the leading
  // mouseMoved (or with buttons unset) the press lands on nothing.
  await send(tabId, "Input.dispatchMouseEvent", {
    type: "mouseMoved",
    x,
    y,
    button: "none",
    buttons: 0,
    pointerType: "mouse",
  });
  try {
    await pressAt(tabId, x, y, how);
  } catch (error) {
    if (!error?.opened) throw error;
    return openedDialog(error.dialog, { clicked: { x, y }, cursor });
  }
  await markTab(tabId);
  return { clicked: { x, y }, cursor, ...(how.plain ? {} : { note: how.name }) };
}

/// The agent cursor, drawn into the page itself so a controlled tab shows the
/// same pointer as the desktop overlay. Fixed-position, pointer-events:none and
/// max z-index, so it is purely decorative and cannot intercept anything.
///
/// Uses the PNG rendered from BubbleView in AgentCursor.swift (not a hand-traced
/// SVG) so Chrome and desktop stay pixel-matched: same glow, fill, rim, shape.
/// The overlay asset is the 2x render (224px shown at 112 CSS px) so it stays as
/// crisp as the desktop panel on Retina/HiDPI displays.
/// Motion mirrors the desktop overlay: slow fade-in, cubic flight with tip
/// following path tangent, and fade-out after Computer Use tools stop (not a
/// short idle after the last pixel move).
const CURSOR_IMG_URL = chrome.runtime.getURL("icons/cursor-224.png");
const CURSOR_HOTSPOT = 56; // OverlayController.hotspot — tip at centre of 112×112
const CURSOR_FADE_IN_MS = 500;
const CURSOR_FADE_OUT_MS = 350;
/** Match desktop `COMPUTER_USE_AGENT_CURSOR_TASK_FADE_SECS` default (8s). */
const CURSOR_TASK_FADE_MS = 8000;

const PAINT_CURSOR_JS = `
  (function paint(x, y, src, fadeInMs, fadeOutMs, taskFadeMs, hotspot) {
    const ID = '__munimAgentCursor';
    const easeInOut = (t) => t * t * (3 - 2 * t);
    const bezier = (p0, p1, p2, p3, t) => {
      const u = 1 - t;
      return u*u*u*p0 + 3*u*u*t*p1 + 3*u*t*t*p2 + t*t*t*p3;
    };
    const bezierTan = (p0, p1, p2, p3, t) => {
      const u = 1 - t;
      return 3*u*u*(p1-p0) + 6*u*t*(p2-p1) + 3*t*t*(p3-p2);
    };

    let el = document.getElementById(ID);
    if (!el) {
      el = document.createElement('div');
      el.id = ID;
      el.style.cssText = 'position:fixed;left:0;top:0;width:112px;height:112px;' +
        'pointer-events:none;z-index:2147483647;opacity:0;will-change:transform,opacity;' +
        'transform-origin:' + hotspot + 'px ' + hotspot + 'px;';
      // Same artwork as desktop BubbleView / MunimAgentCursor (cursor-224.png, 2x).
      const img = document.createElement('img');
      img.src = src;
      img.width = 112;
      img.height = 112;
      img.alt = '';
      img.draggable = false;
      img.style.cssText = 'display:block;width:112px;height:112px;' +
        'transform-origin:' + hotspot + 'px ' + hotspot + 'px;will-change:transform;';
      el.appendChild(img);
      (document.documentElement || document.body).appendChild(el);
      el.__cu = { x: x, y: y, tilt: 0, arc: 1, raf: 0, breatheRaf: 0, phase: 0 };
    } else {
      const img = el.querySelector('img');
      if (img && img.src !== src) img.src = src;
    }

    const st = el.__cu || (el.__cu = { x: x, y: y, tilt: 0, arc: 1, raf: 0, breatheRaf: 0, phase: 0 });
    if (st.raf) { cancelAnimationFrame(st.raf); st.raf = 0; }
    clearTimeout(el.__cuhide);

    // Idle breathe matches BubbleView: scale 1 + 0.03*sin(phase) on the artwork.
    const ensureBreathe = () => {
      if (st.breatheRaf) return;
      const tick = () => {
        const img = el.querySelector('img');
        if (!img || parseFloat(getComputedStyle(el).opacity) < 0.05) {
          st.breatheRaf = 0;
          if (img) img.style.transform = '';
          return;
        }
        st.phase = (st.phase || 0) + 0.045;
        const breathe = 1 + 0.03 * Math.sin(st.phase);
        img.style.transform = 'scale(' + breathe + ')';
        st.breatheRaf = requestAnimationFrame(tick);
      };
      st.breatheRaf = requestAnimationFrame(tick);
    };

    const place = (px, py, tilt) => {
      st.x = px; st.y = py; st.tilt = tilt;
      el.style.transform = 'translate(' + (px - hotspot) + 'px,' + (py - hotspot) +
        'px) rotate(' + tilt + 'rad)';
    };

    const fromX = st.x;
    const fromY = st.y;
    const dx = x - fromX;
    const dy = y - fromY;
    const dist = Math.hypot(dx, dy);
    const fresh = parseFloat(getComputedStyle(el).opacity) < 0.05;

    let waitMs = 80;
    if (fresh) {
      place(x, y, 0);
      el.style.transition = 'opacity ' + fadeInMs + 'ms ease-out';
      // Force style flush so the opacity transition runs from 0.
      void el.offsetWidth;
      el.style.opacity = '1';
      ensureBreathe();
      waitMs = fadeInMs + 40;
    } else if (dist < 3) {
      el.style.transition = 'opacity ' + fadeInMs + 'ms ease-out';
      el.style.opacity = '1';
      place(x, y, 0);
      ensureBreathe();
      waitMs = 60;
    } else {
      el.style.transition = 'opacity 120ms linear';
      el.style.opacity = '1';
      ensureBreathe();
      st.arc *= -1;
      const handle = Math.min(72, Math.max(22, dist * 0.18));
      const nx = -dy / dist;
      const ny = dx / dist;
      let sdx, sdy;
      if (Math.abs(st.tilt) > 0.08) {
        sdx = Math.sin(-st.tilt);
        sdy = -Math.cos(-st.tilt);
      } else {
        sdx = dx / dist;
        sdy = dy / dist;
      }
      const depart = Math.min(handle, dist * 0.28);
      const c1x = fromX + sdx * depart + nx * Math.min(36, dist * 0.10) * st.arc;
      const c1y = fromY + sdy * depart + ny * Math.min(36, dist * 0.10) * st.arc;
      // Approach from below so final tangent is screen-up → tip upright on land.
      const approach = Math.min(handle * 0.85, Math.max(20, dist * 0.16));
      const c2x = x;
      const c2y = y + approach;
      const duration = Math.min(0.85, Math.max(0.28, 0.20 + dist / 1100.0));
      waitMs = Math.round(duration * 1000) + 40;
      const t0 = performance.now();
      const tick = (now) => {
        const u = Math.min(1, (now - t0) / (duration * 1000));
        const t = easeInOut(u);
        const px = bezier(fromX, c1x, c2x, x, t);
        const py = bezier(fromY, c1y, c2y, y, t);
        const tx = bezierTan(fromX, c1x, c2x, x, t);
        const ty = bezierTan(fromY, c1y, c2y, y, t);
        let tilt = st.tilt;
        const len = Math.hypot(tx, ty);
        if (len > 0.001) {
          const desired = -Math.atan2(tx, -ty);
          let delta = desired - tilt;
          while (delta > Math.PI) delta -= Math.PI * 2;
          while (delta < -Math.PI) delta += Math.PI * 2;
          tilt += delta * Math.min(1, 0.12 + t * 0.55);
        }
        place(px, py, tilt);
        if (u < 1) {
          st.raf = requestAnimationFrame(tick);
        } else {
          st.raf = 0;
          place(x, y, 0);
        }
      };
      st.raf = requestAnimationFrame(tick);
    }

    el.__cuhide = setTimeout(function () {
      if (st.breatheRaf) { cancelAnimationFrame(st.breatheRaf); st.breatheRaf = 0; }
      const img = el.querySelector('img');
      if (img) img.style.transform = '';
      el.style.transition = 'opacity ' + fadeOutMs + 'ms ease';
      el.style.opacity = '0';
    }, taskFadeMs);

    const art = !!el.querySelector('img');
    return { ok: true, waitMs: waitMs, hasGlow: art, darkFill: art };
  })
`;

/// Draw the agent pointer flying to a point, and wait until it is there.
/// `wait: false` only starts it, for an action that has already landed: Chrome
/// draws the flight on its own, and a new one starts from wherever it is.
async function paintCursor(tabId, x, y, { wait = true } = {}) {
  try {
    const res = await send(tabId, "Runtime.evaluate", {
      expression:
        `(${PAINT_CURSOR_JS})(${Number(x)}, ${Number(y)}, ${JSON.stringify(CURSOR_IMG_URL)},` +
        ` ${CURSOR_FADE_IN_MS}, ${CURSOR_FADE_OUT_MS}, ${CURSOR_TASK_FADE_MS}, ${CURSOR_HOTSPOT})`,
      returnByValue: true,
    });
    if (res?.exceptionDetails) {
      return { ok: false, reason: res.exceptionDetails.text || "paint evaluate failed" };
    }
    const value = res?.result?.value || { ok: false, reason: "empty paint result" };
    const waitMs = Math.max(0, Math.min(1200, Number(value.waitMs) || 0));
    if (wait && waitMs > 0) {
      await new Promise((resolve) => setTimeout(resolve, waitMs));
    }
    return value;
  } catch (e) {
    // Decorative only — a paint failure must never fail the click.
    return { ok: false, reason: e && e.message ? e.message : String(e) };
  }
}

async function hideCursor(tabId) {
  try {
    await send(tabId, "Runtime.evaluate", {
      expression:
        `(() => {` +
        `  const el = document.getElementById('__munimAgentCursor');` +
        `  if (!el) return false;` +
        `  clearTimeout(el.__cuhide);` +
        `  if (el.__cu && el.__cu.raf) cancelAnimationFrame(el.__cu.raf);` +
        `  if (el.__cu && el.__cu.breatheRaf) cancelAnimationFrame(el.__cu.breatheRaf);` +
        `  if (el.__cu) { el.__cu.raf = 0; el.__cu.breatheRaf = 0; }` +
        `  const img = el.querySelector('img');` +
        `  if (img) img.style.transform = '';` +
        `  el.style.transition = 'opacity ${CURSOR_FADE_OUT_MS}ms ease';` +
        `  el.style.opacity = '0';` +
        `  return true;` +
        `})()`,
      returnByValue: true,
    });
  } catch {
    // Tab may already be gone.
  }
}

/// Find a snapshotted element, scroll it to the middle of the view, and find a
/// point where a press reaches it: the element itself, or its own label. Then
/// say whether real input can reach it there: only in a tab Chrome is showing.
/// When something else is painted over every point (a sticky bar, another
/// checkbox, a dialog), the click fails: pressing there would press that
/// instead. When it can, a probe records which trusted events land on it, so
/// the click can check its hover reached the element before pressing anything.
/// With `early` the probe also takes the move from pointerrawupdate: the same
/// trusted move at the same hit-tested target, but dispatched when it arrives
/// instead of with the page's next frame, which in a background tab is up to a
/// second away. Only secure contexts have the event; `early` in the answer says
/// whether this document does.
const CLICK_TARGET_JS = (index, early = false) => `(() => {
  const dom = (${pageDomInPage.toString()})();
  const labelOf = ${controlLabelInPage.toString()};
  const stateOf = ${controlStateInPage.toString()};
  const el = dom.byIndex(${index});
  if (!el) return { ok: false, reason: 'element ${index} is no longer on the page' };
  // Instant, so a page with smooth scrolling is not measured mid-flight.
  el.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  const clean = (text) => String(text || '').replace(/\\s+/g, ' ').trim();
  const toggle = (el.tagName === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) ||
    /^(checkbox|radio|switch|menuitemcheckbox|menuitemradio)$/i.test(el.getAttribute('role') || '');
  const label = clean(toggle ? labelOf(el, dom) : (el.getAttribute('aria-label') || el.innerText || el.getAttribute('title') || '')).slice(0, 60);
  const describe = (node) => {
    if (!(node instanceof Element)) return 'nothing';
    const idx = node.closest?.('[data-cu-idx]')?.getAttribute('data-cu-idx');
    const text = clean(node.getAttribute('aria-label') || node.innerText).slice(0, 40);
    return (idx !== null && idx !== undefined ? '[' + idx + '] ' : '') + node.tagName.toLowerCase() + (text ? ' "' + text + '"' : '');
  };
  const shown = document.visibilityState === 'visible';
  const found = { ok: true, tag: el.tagName.toLowerCase(), label, href: el.href || null, toggle, before: stateOf(el) };
  window.__cuClickProbe?.done();
  delete window.__cuClickProbe;
  // A press lands on the element itself, or on its own label, or on the
  // decoration of a small widget that holds this control and no other (a
  // checkbox component's box and ripple). Anything else at the point is a
  // different control, a sticky header or a dialog in front: never pressed.
  const controls = 'input:not([type=hidden]),button,select,textarea,a[href],[role=button],[role=link],[role=checkbox],' +
    '[role=radio],[role=switch],[role=option],[role=menuitem],[role=menuitemcheckbox],[role=menuitemradio],[role=tab]';
  const own = (hit) => !!hit && (hit === el || dom.contains(el, hit));
  const belongs = (hit) => {
    if (!hit) return false;
    for (const owner of el.labels || []) if (dom.contains(owner, hit) || owner === hit) return true;
    let common = dom.parent(el);
    while (common instanceof Element && !dom.contains(common, hit) && common !== hit) common = dom.parent(common);
    if (!(common instanceof Element) || common === document.body || common === document.documentElement) return false;
    const box = common.getBoundingClientRect();
    if (box.width * box.height > Math.max(r.width * r.height, 48 * 48) * 12) return false;
    return dom.queryAll(common, controls).every((other) => other === el || dom.contains(el, other) || dom.contains(other, el));
  };
  // The centre first, then points around it, kept inside the viewport.
  const points = [[0.5, 0.5], [0.25, 0.5], [0.75, 0.5], [0.5, 0.25], [0.5, 0.75], [0.2, 0.2], [0.8, 0.8], [0.2, 0.8], [0.8, 0.2]]
    .map(([fx, fy]) => [r.left + r.width * fx, r.top + r.height * fy])
    .filter(([x, y]) => x >= 0 && y >= 0 && x < innerWidth && y < innerHeight);
  if (!points.length) {
    return { ...found, x: r.left + r.width / 2, y: r.top + r.height / 2, reachable: false, covered: true,
      why: 'it is outside the visible page even after scrolling it into view' };
  }
  let chosen = null;
  let through = null;
  let cover = null;
  for (const [x, y] of points) {
    const hit = dom.hit(x, y);
    if (own(hit)) { chosen = [x, y]; break; }
    if (!through && belongs(hit)) through = [x, y];
    if (!cover) cover = hit;
  }
  const via = chosen ? 'own' : through ? 'label' : null;
  const [x, y] = chosen || through || points[0];
  if (!shown) return { ...found, x, y, reachable: false, why: 'the tab is in the background' };
  if (!via) {
    return { ...found, x, y, reachable: false, covered: true,
      why: (cover ? describe(cover) + ' covers it' : 'nothing is painted at its position') + ' even after scrolling it into view' };
  }
  const seen = { hover: false, press: false, click: false };
  const kinds = { pointerover: 'hover', pointermove: 'hover', mousemove: 'hover', pointerdown: 'press', mousedown: 'press', click: 'click' };
  const early = ${early} && 'onpointerrawupdate' in window;
  if (early) kinds.pointerrawupdate = 'hover';
  const accept = (node) => own(node) || (via === 'label' && belongs(node));
  const listener = (e) => {
    if (!e.isTrusted) return;
    const kind = kinds[e.type];
    if (kind === 'click' ? e.composedPath().includes(el) : accept(e.composedPath()[0])) seen[kind] = true;
  };
  for (const type in kinds) addEventListener(type, listener, true);
  window.__cuClickProbe = { seen, done: () => { for (const type in kinds) removeEventListener(type, listener, true); } };
  return { ...found, x, y, reachable: true, via, early };
})()`;

/// The state of a clicked toggle after the press, so the reply can say what
/// it is now rather than leave the agent to assume.
const CLICK_STATE_JS = (index) => `(() => {
  const el = (${pageDomInPage.toString()})().byIndex(${index});
  return el ? { state: (${controlStateInPage.toString()})(el) } : { gone: true };
})()`;

/// What the click probe has seen; `finish` also removes it. Gone means the
/// document it was installed in is gone too: the press navigated.
const CLICK_PROBE_JS = (finish) => `(() => {
  const probe = window.__cuClickProbe;
  if (!probe) return { gone: true };
  if (${finish}) { probe.done(); delete window.__cuClickProbe; }
  return { ...probe.seen };
})()`;

/// How long a hover may take to reach the page. Chrome dispatches mouse moves
/// with the page's next frame, and one for a frame from another site through
/// that frame's own process, so the move can land after Input.dispatchMouseEvent
/// has answered. Read once at once, the probe sometimes had not seen it yet,
/// and a click on an element that had not moved was refused as moved (the
/// macOS e2e "frames in a background tab" flake).
const HOVER_WAIT_MS = 400;

/// How long a press waits, in the tab its window shows, for the frame its
/// hover is handled in. A covered window draws as rarely as a background tab.
const HOVER_FRAME_MS = 50;

/// The probe once it has seen the hover, or as it is after HOVER_WAIT_MS.
/// Woken by the move itself, not by polling: Chrome runs a hidden page's
/// timers about once a second. The probe's own listeners were added first, so
/// by the time these run it has already recorded the move.
const CLICK_HOVER_JS = `new Promise((done) => {
  const probe = window.__cuClickProbe;
  if (!probe) return done({ gone: true });
  if (probe.seen.hover) return done({ ...probe.seen });
  const types = ['pointerrawupdate', 'pointerover', 'pointermove', 'mousemove'];
  let timer;
  const finish = () => {
    clearTimeout(timer);
    for (const type of types) removeEventListener(type, check, true);
    done({ ...probe.seen });
  };
  const check = () => { if (probe.seen.hover) finish(); };
  for (const type of types) addEventListener(type, check, true);
  timer = setTimeout(finish, ${HOVER_WAIT_MS});
})`;

/// What the click probe saw of a mouse move just sent, waiting for it to land.
async function hoverSeen(tabId, frame, failure) {
  const res = await evaluateIn(tabId, frame, { expression: CLICK_HOVER_JS, returnByValue: true, awaitPromise: true });
  if (res?.exceptionDetails) throw new Error(res.exceptionDetails.text || failure);
  return res?.result?.value || {};
}

/// The press as page events, for a tab real input cannot reach. Carries what
/// a real mouse press carries (button state, pointer type, a click count), so
/// controls that check those (menus that open only when buttons === 1) still
/// respond; and, like a real press, a cancelled pointerdown suppresses the
/// mouse events and a cancelled mousedown keeps focus where it was.
const CLICK_EVENTS_JS = (index) => `(() => {
  const el = (${pageDomInPage.toString()})().byIndex(${index});
  if (!el) return { ok: false, reason: 'element ${index} is no longer on the page' };
  const r = el.getBoundingClientRect();
  const x = r.left + r.width / 2;
  const y = r.top + r.height / 2;
  const base = { bubbles: true, cancelable: true, composed: true, view: window, clientX: x, clientY: y,
                 screenX: screenX + x, screenY: screenY + outerHeight - innerHeight + y, button: 0, buttons: 0 };
  const pointer = { pointerId: 1, pointerType: 'mouse', isPrimary: true, width: 1, height: 1 };
  const fire = (Type, type, init) => el.dispatchEvent(new Type(type, { ...base, ...init }));
  fire(PointerEvent, 'pointerover', pointer);
  fire(PointerEvent, 'pointerenter', { ...pointer, bubbles: false, cancelable: false });
  fire(MouseEvent, 'mouseover', {});
  fire(MouseEvent, 'mouseenter', { bubbles: false, cancelable: false });
  fire(PointerEvent, 'pointermove', pointer);
  fire(MouseEvent, 'mousemove', {});
  const mouse = fire(PointerEvent, 'pointerdown', { ...pointer, buttons: 1, pressure: 0.5 });
  if (mouse && fire(MouseEvent, 'mousedown', { buttons: 1, detail: 1 })) el.focus?.();
  fire(PointerEvent, 'pointerup', pointer);
  if (mouse) fire(MouseEvent, 'mouseup', { detail: 1 });
  // A dispatched click still runs the element's activation (links follow,
  // checkboxes toggle); el.click() would say detail 0 and no pointer type.
  fire(PointerEvent, 'click', { ...pointer, detail: 1 });
  return { ok: true };
})()`;

async function evaluateValue(tabId, expression, failure, frame = undefined) {
  const res = await evaluateIn(tabId, frame, { expression, returnByValue: true, userGesture: true });
  if (res?.exceptionDetails) throw new Error(res.exceptionDetails.text || failure);
  return res?.result?.value || {};
}

/// The frame a snapshot index is in, checked to still be there. Undefined for
/// the page itself. A frame that went away (it navigated, or its site's
/// process ended) takes its indices with it.
async function liveFrameForIndex(tabId, index, access) {
  // The index is spliced into the scripts that run in the page, so only a
  // plain snapshot index may reach them: anything else would run as page script.
  if (!Number.isInteger(index) || index < 0) {
    throw new Error("index must be an element index from browser_snapshot");
  }
  const frame = frameForIndex(tabId, index);
  if (!frame) return undefined;
  const sessions = childSessions.get(tabId);
  if (frame.session && !sessions?.has(frame.session)) {
    throw new Error(`element ${index} was in frame "${frame.name || "frame"}", which is no longer on the page — call browser_snapshot again`);
  }
  // The frame may have navigated since the snapshot; its session knows where it is now.
  const url = (frame.world ? null : sessions?.get(frame.session)?.url) || frame.url;
  if (!frameAllowed(access, url)) {
    throw new Error(`element ${index} is in a frame from ${originOf(url)}, which the user's Computer Use policy does not allow here`);
  }
  return frame;
}

/// Turn a point in a frame's document into page coordinates, re-measured now
/// (scrolling the element into view can move the frame too). Says why not
/// when the point is outside what the frame shows.
async function pointInPage(tabId, frame, x, y) {
  if (!frame) return { x, y };
  const now = await currentPlacement(tabId, frame);
  if (!now) return { why: `its frame "${frame.name || "frame"}" is no longer shown on the page` };
  const px = x + now.offset.x;
  const py = y + now.offset.y;
  const clip = now.clip;
  if (clip && !(px >= clip.left && px < clip.right && py >= clip.top && py < clip.bottom)) {
    return { x: px, y: py, why: `it is outside the part of frame "${frame.name || "frame"}" that the page shows` };
  }
  return { x: px, y: py };
}

/// Click a snapshotted element.
///
/// This is a real press through the DevTools input pipeline: trusted events,
/// exactly as a person's mouse makes them. It works in a background tab too,
/// because the debugger session emulates focus (see attach), which keeps the
/// tab rendering without selecting it or raising its window; frameworks that
/// ignore untrusted events (Angular Material buttons) respond to it. Only when
/// real input cannot reach the element (Chrome would not emulate focus, or
/// another element covers it) is the press played as page events on the node
/// itself. `route` says which one ran, and `target` which element it was, so
/// an ignored click can be told from a stale index.
async function clickElement(tabId, index, access, how = clickHow({})) {
  const frame = await liveFrameForIndex(tabId, index, access);
  const found = await evaluateValue(tabId, CLICK_TARGET_JS(index, true), "click failed", frame);
  if (!found.ok) throw new Error(found.reason || "click failed");
  const target = describeTarget(index, found, frame) +
    (how.plain ? "" : ` (${how.name})`);
  // A point in a frame's document is pressed at its place on the page.
  const point = await pointInPage(tabId, frame, found.x, found.y);
  if (point.why && !found.covered) {
    found.covered = true;
    found.why = point.why;
  }
  // Covered or outside the page: a press at that point would land on
  // whatever is there, so nothing is pressed at all.
  if (found.covered) {
    await evaluateValue(tabId, CLICK_PROBE_JS(true), "click failed", frame).catch(() => {});
    throw new Error(
      `not clicked: ${target} cannot be reached — ${found.why}. Nothing was pressed. ` +
        "Close or scroll away what is in front of it, then browser_snapshot again",
    );
  }
  const { x, y } = point;
  let route = "page-events";
  let why = found.why;
  if (found.reachable) {
    try {
      // Hover first and check it reached the element: a press at a point the
      // page reads differently (zoom, a layout shift) would hit something else.
      const move = (at) =>
        send(tabId, "Input.dispatchMouseEvent", { type: "mouseMoved", ...at, button: "none", buttons: 0, pointerType: "mouse" });
      let moving = true;
      const moved = move({ x, y }).then(() => { moving = false; });
      moved.catch(() => {});
      // Chrome answers the move with the page's next frame, up to a second
      // away in a background tab. Where the probe can see it sooner, press as
      // soon as it has: Chrome handles input in order, so the page's own hover
      // handlers still run before the press, and the press is hit-tested after them.
      // What they put off to a later frame or timer may run after it there.
      let hovered = found.early && (await hoverSeen(tabId, frame, "click failed")).hover;
      if (hovered) {
        // In the tab its window shows that frame is a few milliseconds away:
        // take it, for a page that reacts to the hover in a frame or a timer.
        if ((await chrome.tabs.get(tabId)).active) await Promise.race([moved, sleep(HOVER_FRAME_MS)]);
      } else if (!found.early || moving) {
        await moved;
        hovered = (await hoverSeen(tabId, frame, "click failed")).hover;
      }
      if (!hovered) {
        // Chrome 159 (Linux, background tab) sometimes never delivers the
        // first move into a frame from another site, whatever the wait. A
        // nudge and a move back reach it, though not always the first one: on
        // some machines one try failed in half the runs, and four never did.
        // The probe only counts moves that land on the element, so one that
        // hits something else still refuses.
        for (let tries = frame ? 4 : 1; !hovered && tries > 0; tries--) {
          await move({ x: x + 1, y });
          await move({ x, y });
          hovered = (await hoverSeen(tabId, frame, "click failed")).hover;
        }
      }
      if (hovered) {
        try {
          await pressAt(tabId, x, y, how);
        } catch (error) {
          // With the move still unanswered, the page's hover handler opened the
          // dialog, not the press.
          if (!error?.opened || moving) throw error;
          return openedDialog(error.dialog, { ok: true, tag: found.tag, x, y, route: "input", target });
        }
        // A press that navigated took the probe (or the whole context) with
        // it. Otherwise not pressed means not delivered, so the page events
        // below are not a second click.
        const seen = await evaluateValue(tabId, CLICK_PROBE_JS(true), "click failed", frame).catch(() => ({ gone: true }));
        if (seen.press || seen.click || seen.gone) route = "input";
        else why = "real input did not reach it";
      } else {
        // The page moved between finding the point and hovering it. Pressing
        // now could land on something else, so stop here.
        throw new Error(
          `not clicked: ${target} moved before it could be pressed, and the pointer landed on something else. ` +
            "Nothing was pressed; browser_snapshot again",
        );
      }
    } finally {
      await evaluateValue(tabId, CLICK_PROBE_JS(true), "click failed", frame).catch(() => {});
    }
  }
  if (route !== "input" && !how.plain) {
    // Page events can stand in for one plain click, not for a double, right or
    // middle click: those are refused rather than imitated badly.
    throw new Error(`not clicked: ${target} — ${why || "real input could not reach it"}, and a ${how.name} cannot be played as page events. Nothing was pressed`);
  }
  if (route !== "input") {
    let fired;
    try {
      fired = await evaluateValue(tabId, CLICK_EVENTS_JS(index), "click failed", frame);
    } catch (error) {
      if (!error?.opened) throw error;
      return openedDialog(error.dialog, { ok: true, tag: found.tag, x, y, route, why, target });
    }
    if (!fired.ok) throw new Error(fired.reason || "click failed");
  }
  // A checkbox, radio or switch says what it is now.
  let state;
  let note;
  if (found.toggle && how.plain) {
    const after = await evaluateValue(tabId, CLICK_STATE_JS(index), "click failed", frame).catch(() => ({}));
    if (typeof after.state === "string") {
      state = after.state;
      if (after.state === found.before) note = `its state did not change (still ${after.state || "the same"})`;
    }
  }
  const cursor = await paintCursor(tabId, x, y, { wait: false });
  await markTab(tabId);
  return {
    ok: true, tag: found.tag, href: found.href, x, y, route,
    ...(route === "input" ? {} : { why }),
    ...(found.via === "label" ? { via: "label" } : {}),
    ...(state !== undefined ? { state } : {}),
    ...(note ? { note } : {}),
    target, cursor,
  };
}

function describeTarget(index, { tag, label }, frame) {
  return `[${index}] ${tag}${label ? ` "${label}"` : ""}${frame ? ` in frame "${frame.name || "frame"}"` : ""}`;
}

const BUTTON_MASKS = { left: 1, right: 2, middle: 4 };

/** browser_click's button and click count, checked. `plain` is one left click. */
function clickHow(p) {
  const button = p.button ?? "left";
  if (!(button in BUTTON_MASKS)) throw new Error("button must be left, middle or right");
  const count = p.clickCount ?? 1;
  if (!Number.isInteger(count) || count < 1 || count > 3) throw new Error("click_count must be 1, 2 or 3");
  const name = count === 2 ? "double-click" : count === 3 ? "triple-click" : button === "left" ? "click" : `${button} click`;
  return { button, count, mask: BUTTON_MASKS[button], plain: button === "left" && count === 1,
    name: button !== "left" && count > 1 ? `${button} ${name}` : name };
}

/** Press and release `how.count` times, as Chrome numbers a double-click's presses. */
async function pressAt(tabId, x, y, how) {
  for (let n = 1; n <= how.count; n++) {
    const press = { x, y, button: how.button, clickCount: n, pointerType: "mouse" };
    await send(tabId, "Input.dispatchMouseEvent", { type: "mousePressed", ...press, buttons: how.mask });
    await send(tabId, "Input.dispatchMouseEvent", { type: "mouseReleased", ...press, buttons: 0 });
  }
}

async function typeText(tabId, text) {
  await send(tabId, "Input.insertText", { text });
  await markTab(tabId);
  return { typed: text.length };
}

/// Watch the next Tab keydown, so the follow-up can tell a page that handled
/// the key itself (an editor indenting, a widget trapping focus) from one where
/// nothing happened.
const TAB_PROBE_JS = `(() => {
  const probe = { before: document.activeElement };
  probe.listener = (e) => {
    if (e.key !== 'Tab') return;
    probe.event = e;
  };
  addEventListener('keydown', probe.listener, true);
  window.__cuTabProbe = probe;
  return true;
})()`;

/// Finish a Tab press. Chrome runs its own focus traversal only in a page that
/// has focus, and an agent tab in the background never does: the keystroke
/// reaches the page's handlers and then focus stays put, so the next type lands
/// in the field the agent meant to leave. When that happens, move focus to the
/// next element in sequential focus order the way the browser would have.
const TAB_FINISH_JS = `(() => {
  const probe = window.__cuTabProbe;
  delete window.__cuTabProbe;
  if (probe) removeEventListener('keydown', probe.listener, true);
  const name = (el) => {
    if (!el || el === document.body || el === document.documentElement) return null;
    const label = el.getAttribute('aria-label') || el.labels?.[0]?.innerText ||
      el.getAttribute('placeholder') || el.getAttribute('name') || el.getAttribute('title') ||
      (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' ? '' : el.innerText) || el.id || '';
    const index = el.getAttribute('data-cu-idx');
    return (index !== null ? '[' + index + '] ' : '') + el.tagName.toLowerCase() +
      (label ? ' "' + String(label).trim().replace(/\\s+/g, ' ').slice(0, 60) + '"' : '');
  };
  const before = probe ? probe.before : null;
  const active = document.activeElement;
  if (probe && active !== before) return { moved: true, focused: name(active) };
  if (probe?.event?.defaultPrevented) return { moved: false, handled: true, focused: name(active) };
  if (active && (active.tagName === 'IFRAME' || active.tagName === 'FRAME' || active.shadowRoot)) {
    return { moved: false, reason: 'focus is inside a frame or component the extension cannot step through' };
  }
  const shown = (el) => {
    if (el.disabled || el.closest('[inert]') || !el.getClientRects().length) return false;
    const style = getComputedStyle(el);
    return style.visibility !== 'hidden' && style.visibility !== 'collapse';
  };
  // A radio group is one stop: its checked button, or its first if none is.
  const radioStop = (el) => {
    if (el.type !== 'radio' || !el.name) return true;
    const scope = el.form || document;
    const group = Array.from(scope.querySelectorAll('input[type=radio]'))
      .filter((r) => r.name === el.name && shown(r));
    const checked = group.find((r) => r.checked);
    return checked ? checked === el : group[0] === el;
  };
  const sel = 'a[href], area[href], button, input:not([type=hidden]), select, textarea, iframe, ' +
    'summary, [contenteditable]:not([contenteditable=false]), [tabindex]';
  const stops = Array.from(document.querySelectorAll(sel))
    .filter((el) => el.tabIndex >= 0 && shown(el) && radioStop(el));
  const order = stops.filter((el) => el.tabIndex > 0).sort((a, b) => a.tabIndex - b.tabIndex)
    .concat(stops.filter((el) => el.tabIndex === 0));
  const at = order.indexOf(active);
  let next;
  if (at >= 0) next = order[at + 1];
  else if (active && active !== document.body && active !== document.documentElement) {
    next = order.find((el) => active.compareDocumentPosition(el) & Node.DOCUMENT_POSITION_FOLLOWING);
  } else next = order[0];
  if (!next) return { moved: false, reason: 'focus is already on the last element of the page' };
  next.focus();
  if (document.activeElement !== next) return { moved: false, reason: 'the next element refused focus' };
  // Tabbing into a text field selects its contents, as it does for a person.
  if (next.tagName === 'TEXTAREA' || (next.tagName === 'INPUT' && typeof next.select === 'function' &&
      /^(text|search|url|tel|email|password|number)$/.test(next.type))) {
    try { next.select(); } catch {}
  }
  return { moved: true, focused: name(next) };
})()`;

/// Note the focused text field before a Backspace, and watch whether the page
/// takes the key for itself, so the follow-up can check the field changed.
/// Values stay in the page: only whether they changed comes back.
const EDIT_PROBE_JS = `(() => {
  let el = document.activeElement;
  while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
  const field = !!el && (el.tagName === 'TEXTAREA' ||
    (el.tagName === 'INPUT' && !/^(button|checkbox|color|file|hidden|image|radio|range|reset|submit)$/.test(el.type)));
  if (!field && !el?.isContentEditable) { window.__cuEditProbe = { el: null }; return false; }
  const state = () => {
    if (field) {
      let start = null, end = null;
      try { start = el.selectionStart; end = el.selectionEnd; } catch {}
      return { value: el.value, start, end };
    }
    const sel = getSelection();
    return { value: el.textContent, start: sel?.focusOffset ?? null, end: sel?.anchorOffset ?? null };
  };
  const probe = { el, field, state, before: state(), events: [] };
  probe.listener = (e) => {
    if (e.type === 'keydown' && e.key !== 'Backspace') return;
    if (e.composedPath().includes(el)) probe.events.push(e);
  };
  probe.done = () => { for (const type of ['keydown', 'beforeinput']) removeEventListener(type, probe.listener, true); };
  for (const type of ['keydown', 'beforeinput']) addEventListener(type, probe.listener, true);
  window.__cuEditProbe = probe;
  return true;
})()`;

/// Finish a Backspace. Chrome runs a key's editing action only in a page that
/// has focus, and an agent tab in the background never does: the page sees the
/// keydown and the field keeps its text (#54). When the field did not change
/// and the page did not take the key for itself, delete the way the browser
/// would have, the character before the caret or the selection, with the
/// input event a page listens for. A field that still does not change is an
/// error, never a success.
const EDIT_FINISH_JS = `(() => {
  const probe = window.__cuEditProbe;
  delete window.__cuEditProbe;
  if (!probe?.el) return { checked: false };
  probe.done();
  const { el, field, state, before } = probe;
  const same = (a, b) => a.value === b.value && a.start === b.start && a.end === b.end;
  let active = document.activeElement;
  while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement;
  if (active !== el) return { checked: true, edited: true, note: 'focus moved off the field' };
  if (!same(before, state())) return { checked: true, edited: true };
  // A page that cancels the key (a chip input removing a tag, an editor with
  // its own undo) decided what Backspace does; do not delete on top of that.
  if (probe.events.some((e) => e.defaultPrevented)) return { checked: true, edited: false, handled: true };
  const empty = before.value === '' || (before.start === 0 && before.end === 0);
  if (empty) return { checked: true, edited: false, note: 'there was nothing before the caret to delete' };
  try { document.execCommand('delete'); } catch {}
  if (!same(before, state())) return { checked: true, edited: true, fallback: true };
  if (field && before.start !== null) {
    let start = Math.min(before.start, before.end), end = Math.max(before.start, before.end);
    if (start === end) {
      start -= 1;
      // Never split a character made of two UTF-16 units (most emoji).
      if (start > 0 && /[\\uDC00-\\uDFFF]/.test(el.value[start]) && /[\\uD800-\\uDBFF]/.test(el.value[start - 1])) start -= 1;
    }
    try {
      el.setRangeText('', start, end, 'end');
      el.dispatchEvent(new InputEvent('input', { bubbles: true, composed: true, inputType: 'deleteContentBackward' }));
    } catch {}
    if (!same(before, state())) return { checked: true, edited: true, fallback: true };
  }
  return { checked: true, edited: false };
})()`;

// ── keys ────────────────────────────────────────────────────────────────────
//
// A key goes to the tab's own page through the DevTools input pipeline, never
// to the OS: a desktop keystroke lands in whichever Chrome window is in front,
// which can be the user's. Chrome keeps these events to the page (Cmd+W does
// not close the tab, Cmd+Q does not quit), and focus emulation (see attach)
// lets their editing action run in a tab the user is not looking at.

const MODIFIER_BITS = { Alt: 1, Control: 2, Meta: 4, Shift: 8 };
const MODIFIER_NAMES = {
  alt: "Alt", option: "Alt", opt: "Alt",
  ctrl: "Control", control: "Control",
  cmd: "Meta", command: "Meta", meta: "Meta", super: "Meta", win: "Meta", windows: "Meta",
  shift: "Shift",
};
/** Named keys: [windowsVirtualKeyCode, code, text]. */
const NAMED_KEYS = {
  Enter: [13, "Enter", "\r"], Tab: [9, "Tab"], Escape: [27, "Escape"], Backspace: [8, "Backspace"],
  Delete: [46, "Delete"], Insert: [45, "Insert"], Home: [36, "Home"], End: [35, "End"],
  PageUp: [33, "PageUp"], PageDown: [34, "PageDown"],
  ArrowUp: [38, "ArrowUp"], ArrowDown: [40, "ArrowDown"], ArrowLeft: [37, "ArrowLeft"], ArrowRight: [39, "ArrowRight"],
  " ": [32, "Space", " "],
  ...Object.fromEntries(Array.from({ length: 12 }, (_, i) => [`F${i + 1}`, [112 + i, `F${i + 1}`]])),
};
const KEY_ALIASES = {
  return: "Enter", enter: "Enter", esc: "Escape", escape: "Escape", tab: "Tab", backspace: "Backspace",
  delete: "Delete", del: "Delete", forwarddelete: "Delete", insert: "Insert", ins: "Insert",
  home: "Home", end: "End", pageup: "PageUp", pgup: "PageUp", pagedown: "PageDown", pgdn: "PageDown",
  up: "ArrowUp", down: "ArrowDown", left: "ArrowLeft", right: "ArrowRight",
  arrowup: "ArrowUp", arrowdown: "ArrowDown", arrowleft: "ArrowLeft", arrowright: "ArrowRight",
  space: " ", spacebar: " ",
};
/** US-layout punctuation: [windowsVirtualKeyCode, code]. */
const PUNCTUATION = {
  ";": [186, "Semicolon"], "=": [187, "Equal"], ",": [188, "Comma"], "-": [189, "Minus"], ".": [190, "Period"],
  "/": [191, "Slash"], "`": [192, "Backquote"], "[": [219, "BracketLeft"], "\\": [220, "Backslash"],
  "]": [221, "BracketRight"], "'": [222, "Quote"],
};
/** Shifted characters and the key they are typed on. */
const SHIFTED = {
  "!": "1", "@": "2", "#": "3", $: "4", "%": "5", "^": "6", "&": "7", "*": "8", "(": "9", ")": "0",
  _: "-", "+": "=", "{": "[", "}": "]", "|": "\\", ":": ";", '"': "'", "<": ",", ">": ".", "?": "/", "~": "`",
};
/**
 * On macOS a key's editing action comes from the Cocoa key bindings, which
 * events sent through DevTools skip; without these commands Cmd+A selects
 * nothing. Elsewhere Blink maps the keys itself. Home and End move within the
 * line here, as they do on Windows and Linux, not scroll the page.
 */
const MAC_EDIT_COMMANDS = {
  Backspace: "deleteBackward", "Shift+Backspace": "deleteBackward",
  "Alt+Backspace": "deleteWordBackward", "Meta+Backspace": "deleteToBeginningOfLine",
  Delete: "deleteForward", "Alt+Delete": "deleteWordForward", "Meta+Delete": "deleteToEndOfLine",
  ArrowUp: "moveUp", ArrowDown: "moveDown", ArrowLeft: "moveLeft", ArrowRight: "moveRight",
  "Shift+ArrowUp": "moveUpAndModifySelection", "Shift+ArrowDown": "moveDownAndModifySelection",
  "Shift+ArrowLeft": "moveLeftAndModifySelection", "Shift+ArrowRight": "moveRightAndModifySelection",
  "Alt+ArrowLeft": "moveWordLeft", "Alt+ArrowRight": "moveWordRight",
  "Shift+Alt+ArrowLeft": "moveWordLeftAndModifySelection", "Shift+Alt+ArrowRight": "moveWordRightAndModifySelection",
  "Meta+ArrowLeft": "moveToBeginningOfLine", "Meta+ArrowRight": "moveToEndOfLine",
  "Shift+Meta+ArrowLeft": "moveToBeginningOfLineAndModifySelection",
  "Shift+Meta+ArrowRight": "moveToEndOfLineAndModifySelection",
  "Meta+ArrowUp": "moveToBeginningOfDocument", "Meta+ArrowDown": "moveToEndOfDocument",
  "Shift+Meta+ArrowUp": "moveToBeginningOfDocumentAndModifySelection",
  "Shift+Meta+ArrowDown": "moveToEndOfDocumentAndModifySelection",
  Home: "moveToBeginningOfLine", End: "moveToEndOfLine",
  "Shift+Home": "moveToBeginningOfLineAndModifySelection", "Shift+End": "moveToEndOfLineAndModifySelection",
  "Meta+Home": "moveToBeginningOfDocument", "Meta+End": "moveToEndOfDocument",
  "Shift+Meta+Home": "moveToBeginningOfDocumentAndModifySelection",
  "Shift+Meta+End": "moveToEndOfDocumentAndModifySelection",
  "Meta+KeyA": "selectAll", "Meta+KeyC": "copy", "Meta+KeyX": "cut", "Meta+KeyV": "paste",
  "Meta+KeyZ": "undo", "Shift+Meta+KeyZ": "redo",
};
/** Shortcuts that use Cmd on macOS and Ctrl elsewhere. */
const PRIMARY_SHORTCUT_KEYS = new Set(["KeyA", "KeyC", "KeyX", "KeyV", "KeyZ", "KeyY", "Home", "End"]);

let macPlatform = null;
async function isMacPlatform() {
  if (macPlatform === null) {
    try {
      macPlatform = (await chrome.runtime.getPlatformInfo()).os === "mac";
    } catch {
      macPlatform = /mac/i.test(globalThis.navigator?.platform ?? "");
    }
  }
  return macPlatform;
}

/**
 * Work out the events for one key press: `key` is a key name ("Enter", "a",
 * "ArrowLeft") or a combination ("cmd+a"), `modifiers` names held keys.
 * Editing shortcuts are made to mean the same on every platform: Ctrl+A on a
 * Mac and Cmd+A on Windows both select all, and the reply says so.
 */
function resolveKeyPress(rawKey, rawModifiers, mac) {
  if (typeof rawKey !== "string" || !rawKey || rawKey.length > 40) {
    throw new Error("key must be a key name such as Enter, a, ArrowLeft or Delete");
  }
  if (rawModifiers !== undefined && (!Array.isArray(rawModifiers) || rawModifiers.length > 4)) {
    throw new Error("modifiers must be a list of up to four of cmd, ctrl, alt, shift");
  }
  const names = [...(rawModifiers ?? [])];
  let keyName = rawKey;
  // "cmd+a", "Ctrl+Shift+Z": the last part is the key ("cmd++" is Cmd with +).
  if (rawKey.length > 1 && rawKey.includes("+")) {
    const parts = rawKey.endsWith("++") ? [...rawKey.slice(0, -2).split("+"), "+"] : rawKey.split("+");
    keyName = parts.pop();
    names.push(...parts);
  }
  let bits = 0;
  for (const name of names) {
    const modifier = typeof name === "string" ? MODIFIER_NAMES[name.trim().toLowerCase()] : undefined;
    if (!modifier) throw new Error(`unknown modifier ${JSON.stringify(name)} — use cmd, ctrl, alt or shift`);
    bits |= MODIFIER_BITS[modifier];
  }
  let key;
  let code;
  let vk;
  let text;
  const named = NAMED_KEYS[keyName] ? keyName : KEY_ALIASES[keyName.toLowerCase()];
  if (named !== undefined) {
    key = named;
    [vk, code, text] = NAMED_KEYS[named];
  } else if ([...keyName].length === 1) {
    const char = keyName;
    const base = SHIFTED[char];
    if (base) bits |= MODIFIER_BITS.Shift;
    const plain = base ?? char;
    if (/^[a-z]$/i.test(plain)) {
      code = `Key${plain.toUpperCase()}`;
      vk = plain.toUpperCase().charCodeAt(0);
      // A capital letter is typed with Shift; a Shift press types a capital.
      if (plain !== plain.toLowerCase()) bits |= MODIFIER_BITS.Shift;
      key = bits & MODIFIER_BITS.Shift ? plain.toUpperCase() : plain.toLowerCase();
    } else if (/^[0-9]$/.test(plain)) {
      code = `Digit${plain}`;
      vk = plain.charCodeAt(0);
      key = char;
    } else if (PUNCTUATION[plain]) {
      [vk, code] = PUNCTUATION[plain];
      key = char;
    } else {
      key = char;
      vk = 0;
      code = "";
    }
    text = key;
  } else {
    throw new Error(
      `unknown key ${JSON.stringify(keyName)} — use a single character or one of Enter, Tab, Escape, Backspace, ` +
        "Delete, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, Insert, Space, F1-F12",
    );
  }
  const notes = [];
  // The same editing shortcut on every platform.
  if (PRIMARY_SHORTCUT_KEYS.has(code) && !(bits & MODIFIER_BITS.Alt)) {
    const has = (name) => (bits & MODIFIER_BITS[name]) !== 0;
    const label = (b) => comboLabel(b, key, code);
    const asked = bits;
    if (mac && has("Control") && !has("Meta")) {
      bits = (bits & ~MODIFIER_BITS.Control) | MODIFIER_BITS.Meta;
      // Redo is Cmd+Shift+Z on a Mac.
      if (code === "KeyY") {
        code = "KeyZ";
        vk = 90;
        bits |= MODIFIER_BITS.Shift;
        key = "Z";
      }
    } else if (!mac && has("Meta") && !has("Control")) {
      bits = (bits & ~MODIFIER_BITS.Meta) | MODIFIER_BITS.Control;
    }
    if (bits !== asked) notes.push(`sent ${label(asked)} as ${label(bits)}, the same shortcut on this ${mac ? "Mac" : "computer"}`);
  }
  // Ctrl, Cmd and Alt combinations type nothing; Shift does.
  if (bits & (MODIFIER_BITS.Control | MODIFIER_BITS.Meta | MODIFIER_BITS.Alt)) text = undefined;
  const lookup = [
    bits & MODIFIER_BITS.Shift ? "Shift+" : "",
    bits & MODIFIER_BITS.Alt ? "Alt+" : "",
    bits & MODIFIER_BITS.Control ? "Control+" : "",
    bits & MODIFIER_BITS.Meta ? "Meta+" : "",
    code?.startsWith("Key") ? code : key,
  ].join("");
  const command = mac ? MAC_EDIT_COMMANDS[lookup] : undefined;
  return {
    key, code, vk, text, modifiers: bits,
    commands: command ? [command] : [],
    label: comboLabel(bits, key, code),
    note: notes.join("; ") || null,
  };
}

function comboLabel(bits, key, code) {
  const parts = [];
  if (bits & MODIFIER_BITS.Control) parts.push("Ctrl");
  if (bits & MODIFIER_BITS.Alt) parts.push("Alt");
  if (bits & MODIFIER_BITS.Shift) parts.push("Shift");
  if (bits & MODIFIER_BITS.Meta) parts.push("Cmd");
  const name = key === " " ? "Space" : code?.startsWith("Key") ? code.slice(3) : key;
  return [...parts, name].join("+");
}

/// Send one resolved key press: down (with its text and editing command),
/// then up.
async function dispatchKey(tabId, press) {
  const base = {
    key: press.key, code: press.code, windowsVirtualKeyCode: press.vk, nativeVirtualKeyCode: press.vk,
    modifiers: press.modifiers,
  };
  await send(tabId, "Input.dispatchKeyEvent", {
    type: press.text ? "keyDown" : "rawKeyDown",
    ...base,
    ...(press.text ? { text: press.text, unmodifiedText: press.text } : {}),
    ...(press.commands.length ? { commands: press.commands } : {}),
  });
  await send(tabId, "Input.dispatchKeyEvent", { type: "keyUp", ...base });
}

/// Where focus is after a key, and how much text is selected there: lengths
/// only, never the text.
const KEY_RESULT_JS = `(() => {
  let el = document.activeElement;
  while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
  if (!el || el === document.body || el === document.documentElement) return { focused: null };
  const label = el.getAttribute('aria-label') || el.labels?.[0]?.innerText || el.getAttribute('placeholder') ||
    el.getAttribute('name') || el.getAttribute('title') ||
    (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' ? '' : el.innerText) || el.id || '';
  const index = el.getAttribute('data-cu-idx');
  const focused = (index !== null ? '[' + index + '] ' : '') + el.tagName.toLowerCase() +
    (label ? ' "' + String(label).trim().replace(/\\s+/g, ' ').slice(0, 60) + '"' : '');
  let selected = null;
  try {
    if (typeof el.selectionStart === 'number') selected = Math.abs(el.selectionEnd - el.selectionStart);
  } catch {}
  if (selected === null && el.isContentEditable) {
    const sel = (el.getRootNode().getSelection?.() || getSelection());
    selected = sel ? sel.toString().length : null;
  }
  return { focused, selected };
})()`;

/// The frame keys go to now: the deepest one that has focus, or undefined
/// when focus is in the page itself. Keys are sent to the tab and Chrome
/// routes them there, so the checks that follow a key must look there too.
async function focusedFrame(tabId) {
  const res = await send(tabId, "Runtime.evaluate", {
    expression: `(() => {
      let el = document.activeElement;
      while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
      return !!el && (el.tagName === 'IFRAME' || el.tagName === 'FRAME');
    })()`,
    returnByValue: true,
  });
  if (res?.result?.value !== true) return undefined;
  let best;
  for (const frame of await tabFrames(tabId)) {
    if (frame.main) continue;
    const focus = await evaluateIn(tabId, frame, { expression: "document.hasFocus()", returnByValue: true }).catch(() => null);
    if (focus?.result?.value === true && (!best || frame.depth > best.depth)) best = frame;
  }
  return best;
}

async function pressKey(tabId, rawKey, rawModifiers) {
  const press = resolveKeyPress(rawKey, rawModifiers, await isMacPlatform());
  const tab = press.key === "Tab" && press.modifiers === 0;
  const backspace = press.key === "Backspace" && press.modifiers === 0;
  const frame = await focusedFrame(tabId).catch(() => undefined);
  if (tab) await evaluateIn(tabId, frame, { expression: TAB_PROBE_JS, returnByValue: true });
  if (backspace) await evaluateIn(tabId, frame, { expression: EDIT_PROBE_JS, returnByValue: true });
  const pressed = { pressed: press.label, ...(press.note ? { note: press.note } : {}) };
  try {
    await dispatchKey(tabId, press);
  } catch (error) {
    // The key reached the page: that is what opened the dialog.
    if (!error?.opened) throw error;
    return openedDialog(error.dialog, pressed);
  }
  if (backspace) return finishBackspace(tabId, frame);
  if (!tab) {
    const after = await evaluateValue(tabId, KEY_RESULT_JS, "key press failed", frame).catch(() => ({}));
    const where = frame && after.focused ? ` in frame "${await nameOfFrame(tabId, frame)}"` : "";
    return {
      ...pressed,
      ...(after.focused ? { focused: after.focused + where } : {}),
      ...(Number.isInteger(after.selected) && after.selected > 0 ? { selected: after.selected } : {}),
    };
  }
  const res = await evaluateIn(tabId, frame, { expression: TAB_FINISH_JS, returnByValue: true });
  const focus = res?.result?.value || {};
  // Reporting success when focus stayed put sent the next type into the wrong
  // field, so an unmoved Tab is an error the agent can act on.
  if (!focus.moved && !focus.handled) {
    throw new Error(
      `Tab did not move focus (${focus.reason || "the page did not respond"}) — ` +
        "click the field you want with browser_click instead",
    );
  }
  return { ...pressed, focused: focus.focused ?? null, handledByPage: focus.handled === true };
}

// ── replacing a field's value ───────────────────────────────────────────────

/**
 * The text field a snapshot index names, inside the page. A snapshot can list
 * the wrapper around a field (a form-field component, a label) rather than
 * the field itself; a wrapper holding exactly one field stands for it.
 */
function fillTargetInPage(index, dom) {
  const found = dom.byIndex(index);
  if (!found) return { reason: `element ${index} is no longer on the page — call browser_snapshot again` };
  const textInput = (node) => node.tagName === "TEXTAREA" || (node.tagName === "INPUT" &&
    !/^(button|checkbox|color|file|hidden|image|radio|range|reset|submit)$/.test(node.type));
  const editable = (node) => textInput(node) || node.isContentEditable;
  let el = found;
  if (!editable(el)) {
    const inner = dom.queryAll(el, "input,textarea,[contenteditable]").filter(editable)
      .filter((node, _, all) => !all.some((other) => other !== node && other.contains(node)));
    if (inner.length !== 1) {
      return {
        reason: `element ${index} is not a text field` +
          (inner.length > 1 ? ` (it holds ${inner.length}; pass the index of one of them)` : ""),
      };
    }
    el = inner[0];
  }
  // A contenteditable's editing host is its outermost editable ancestor.
  let host = el;
  if (!textInput(el)) {
    for (let up = dom.parent(el); up instanceof Element && up.isContentEditable; up = dom.parent(up)) host = up;
  }
  return { el: host, field: textInput(host) };
}

/// Focus the field and select everything in it, so the text that follows
/// replaces it. Remembers the old value on the element to tell, afterwards,
/// whether anything reached it.
const FILL_PREPARE_JS = (index) => `(() => {
  const dom = (${pageDomInPage.toString()})();
  const target = (${fillTargetInPage.toString()})(${index}, dom);
  if (!target.el) return { ok: false, reason: target.reason };
  const { el, field } = target;
  if (el.disabled) return { ok: false, reason: 'element ${index} is disabled' };
  if (field && el.readOnly) return { ok: false, reason: 'element ${index} is read-only' };
  el.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' });
  el.focus({ preventScroll: true });
  let active = document.activeElement;
  while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement;
  if (active !== el && !(el.contains(active))) return { ok: false, reason: 'element ${index} would not take focus' };
  const value = () => field ? el.value : el.innerText;
  el.__cuFillBefore = value();
  // The check reads this element back rather than looking the index up again:
  // an inline editor (a title that turns back into a plain span once it gets
  // input) no longer resolves as a text field, though the text is in it.
  globalThis.__cuFillTarget = { index: ${index}, el, field };
  // Whether Chrome's input reaches the field at all. A page that receives it
  // and refuses or reshapes it has decided; one it never reached has not.
  el.__cuFillSeen?.done();
  const seen = { reached: false };
  const listener = (e) => { if (e.isTrusted && e.composedPath().includes(el)) seen.reached = true; };
  addEventListener('beforeinput', listener, true);
  seen.done = () => removeEventListener('beforeinput', listener, true);
  el.__cuFillSeen = seen;
  if (field) {
    el.select();
  } else {
    const selection = el.getRootNode().getSelection?.() || getSelection();
    const range = document.createRange();
    range.selectNodeContents(el);
    selection.removeAllRanges();
    selection.addRange(range);
  }
  const label = (el.getAttribute('aria-label') || el.labels?.[0]?.innerText || el.getAttribute('placeholder') ||
    el.getAttribute('name') || '').replace(/\\s+/g, ' ').trim().slice(0, 60);
  return {
    ok: true,
    tag: el.tagName.toLowerCase() + (el.tagName === 'INPUT' && el.type !== 'text' ? '[' + el.type + ']' : ''),
    label,
  };
})()`;

/// After the text went in: whether the field now holds exactly it. A field
/// Chrome's input never reached (no beforeinput at all) is set directly, with
/// the input event a framework listens for; a page that got the input and
/// refused or reshaped it is left as it decided. Only a non-secret value comes
/// back, and only when it differs from what was asked for.
const FILL_CHECK_JS = (index, expected) => `(() => {
  const saved = globalThis.__cuFillTarget;
  delete globalThis.__cuFillTarget;
  let target = saved?.index === ${index} && saved.el.isConnected ? saved : null;
  if (!target) {
    const dom = (${pageDomInPage.toString()})();
    target = (${fillTargetInPage.toString()})(${index}, dom);
  }
  const prepared = saved?.el || target.el;
  const seen = prepared?.__cuFillSeen;
  const reached = seen?.reached === true;
  const before = prepared?.__cuFillBefore;
  seen?.done();
  if (prepared) {
    delete prepared.__cuFillSeen;
    delete prepared.__cuFillBefore;
  }
  // The page replaced the element after the text reached it: that is input
  // taken, not a failure, though what the field holds now cannot be read.
  if (!target.el) return reached ? { ok: true, gone: true } : { ok: false, reason: target.reason };
  const { el, field } = target;
  const expected = ${JSON.stringify(expected)};
  const value = () => field ? el.value : el.innerText;
  // innerText renders block breaks and trailing newlines its own way.
  const norm = (text) => field ? text : text.replace(/\\s+/g, ' ').trim();
  let fallback = false;
  const editable = field || el.isContentEditable;
  if (editable && norm(value()) !== norm(expected) && value() === before && !reached) {
    if (field) {
      const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), 'value')?.set;
      if (setter) setter.call(el, expected); else el.value = expected;
    } else {
      el.textContent = expected;
    }
    el.dispatchEvent(new InputEvent('input', { bubbles: true, composed: true, inputType: 'insertReplacementText', data: expected }));
    fallback = true;
  }
  const now = value();
  const matches = norm(now) === norm(expected);
  const secret = el.tagName === 'INPUT' && el.type === 'password';
  return {
    ok: true, matches, fallback, length: now.length,
    ...(matches || secret ? {} : { value: now.slice(0, 300) }),
  };
})()`;

/// Replace a field's whole value: focus it by its snapshot index, select all
/// of it, then put the new text in through Chrome's own text input, so the
/// page sees the beforeinput/input events of a person typing (trusted, like a
/// paste over a selection). Works on input, textarea and contenteditable,
/// including inside open shadow roots, in a background tab.
async function fillElement(tabId, index, text, access) {
  if (!Number.isInteger(index) || index < 0) {
    throw new Error("index must be an element index from browser_snapshot");
  }
  if (typeof text !== "string") throw new Error("text is required (pass an empty string to clear the field)");
  const frame = await liveFrameForIndex(tabId, index, access);
  const found = await evaluateValue(tabId, FILL_PREPARE_JS(index), "fill failed", frame);
  if (!found.ok) throw new Error(found.reason || "fill failed");
  // Chrome's text and key input goes to the focused frame, which focusing the
  // field made this one.
  if (text === "") {
    // Nothing to insert: delete the selection the way a person would.
    await dispatchKey(tabId, resolveKeyPress("Backspace", [], await isMacPlatform()));
  } else {
    await send(tabId, "Input.insertText", { text });
  }
  // When Chrome's input never reached the field (a Chrome that would not
  // emulate focus, say), the check sets the value directly, once.
  const check = await evaluateValue(tabId, FILL_CHECK_JS(index, text), "fill failed", frame);
  if (!check.ok) throw new Error(check.reason || "fill failed");
  await markTab(tabId);
  if (check.gone) {
    return {
      filled: true,
      target: describeTarget(index, found, frame),
      length: [...text].length,
      matches: null,
      note: "the text reached the field, then the page replaced the element, so its value could not be read back — " +
        "call browser_snapshot to see what it shows before filling again",
    };
  }
  return {
    filled: true,
    target: describeTarget(index, found, frame),
    length: [...text].length,
    matches: check.matches,
    ...(check.fallback ? { note: "Chrome's text input did not reach the field, so the extension set its value directly" } : {}),
    ...(check.matches ? {} : { actualLength: check.length, ...(typeof check.value === "string" ? { value: check.value } : {}) }),
  };
}

/// Most option values one browser_select_option call may name.
const SELECT_MAX_VALUES = 100;

/// Choose options of a native select by value or visible label, the way a
/// person's choice in Chrome's popup lands: the options change, then the page
/// gets input and change events. Chrome draws a select's popup outside the
/// page, where neither a snapshot nor a click can reach it, which is why this
/// exists. A label matches whole, case-insensitively when nothing matches
/// exactly; a missing or disabled option changes nothing and lists the options.
const SELECT_OPTION_JS = (index, wanted) => `(() => {
  const dom = (${pageDomInPage.toString()})();
  const el = dom.byIndex(${index});
  if (!el) return { ok: false, reason: 'element ${index} is no longer on the page — call browser_snapshot again' };
  const clean = (text) => String(text || '').replace(/\\s+/g, ' ').trim();
  if (el.tagName !== 'SELECT') {
    const role = el.getAttribute('role');
    return { ok: false, reason: 'element ${index} is ' + el.tagName.toLowerCase() + (role ? '[role=' + role + ']' : '') +
      ', not a native select. A custom dropdown is opened with browser_click, then its option is clicked' };
  }
  if (el.matches(':disabled')) return { ok: false, reason: 'element ${index} is disabled' };
  const wanted = ${JSON.stringify(wanted)};
  if (wanted.length > 1 && !el.multiple) {
    return { ok: false, reason: 'element ${index} takes one choice (it has no multiple attribute) and ' + wanted.length + ' were given' };
  }
  const options = [...el.options];
  const label = (option) => clean(option.label || option.text);
  const pick = (value) => options.find((option) => option.value === value) ||
    options.find((option) => label(option) === clean(value)) ||
    options.find((option) => label(option).toLowerCase() === clean(value).toLowerCase());
  const listed = () => options.slice(0, 40).map((option) => ({ value: option.value, label: label(option), disabled: option.disabled }));
  const chosen = [];
  const missing = [];
  for (const value of wanted) {
    const option = pick(value);
    if (!option) missing.push(value);
    else if (option.disabled) return { ok: false, reason: 'option "' + label(option) + '" of element ${index} is disabled' };
    else if (!chosen.includes(option)) chosen.push(option);
  }
  if (missing.length) return { ok: false, missing, options: listed(), more: Math.max(0, options.length - 40) };
  el.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' });
  el.focus({ preventScroll: true });
  const before = options.map((option) => option.selected);
  if (el.multiple) for (const option of options) option.selected = chosen.includes(option);
  else chosen[0].selected = true;
  const changed = options.some((option, at) => option.selected !== before[at]);
  // A person's choice fires these only when the selection changed.
  if (changed) {
    el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  }
  const name = clean(el.getAttribute('aria-label') || el.labels?.[0]?.innerText || el.getAttribute('name') || el.id).slice(0, 60);
  return { ok: true, tag: 'select', label: name, changed, selected: [...el.selectedOptions].map(label) };
})()`;

/// browser_select_option: choose one option (or several, on a multiple select)
/// of a snapshotted native select. Works in a background tab: nothing is
/// pressed and Chrome's popup never opens.
async function selectOption(tabId, index, values, access) {
  if (!Number.isInteger(index) || index < 0) {
    throw new Error("index must be an element index from browser_snapshot");
  }
  const wanted = typeof values === "string" ? [values] : values;
  if (!Array.isArray(wanted) || wanted.length === 0 || wanted.length > SELECT_MAX_VALUES ||
      !wanted.every((value) => typeof value === "string")) {
    throw new Error(`values must list 1 to ${SELECT_MAX_VALUES} option values or labels, as strings`);
  }
  const frame = await liveFrameForIndex(tabId, index, access);
  let result;
  try {
    result = await evaluateValue(tabId, SELECT_OPTION_JS(index, wanted), "select failed", frame);
  } catch (error) {
    // The page's change handler opened a dialog: the choice is made, the page waits.
    if (!error?.opened) throw error;
    return openedDialog(error.dialog, { selected: wanted, changed: true, target: `[${index}] select` });
  }
  if (!result.ok && result.missing) {
    const options = (result.options || [])
      .map((option) => `"${option.label}"${option.value !== option.label ? ` (value "${option.value}")` : ""}${option.disabled ? " disabled" : ""}`)
      .join(", ");
    throw new Error(
      `nothing chosen: element ${index} has no option ${result.missing.map((value) => JSON.stringify(value)).join(" or ")}. ` +
        `Its options: ${options || "none"}${result.more ? `, and ${result.more} more` : ""}`,
    );
  }
  if (!result.ok) throw new Error(result.reason || "select failed");
  await markTab(tabId);
  return {
    selected: result.selected,
    changed: result.changed,
    target: describeTarget(index, result, frame),
  };
}

/// The pointer's arrival as page events, for a tab real input cannot reach:
/// handlers that open menus on hover respond; CSS :hover does not follow.
const HOVER_EVENTS_JS = (index) => `(() => {
  const el = (${pageDomInPage.toString()})().byIndex(${index});
  if (!el) return { ok: false, reason: 'element ${index} is no longer on the page' };
  const r = el.getBoundingClientRect();
  const x = r.left + r.width / 2;
  const y = r.top + r.height / 2;
  const base = { bubbles: true, cancelable: true, composed: true, view: window, clientX: x, clientY: y, button: 0, buttons: 0 };
  const pointer = { pointerId: 1, pointerType: 'mouse', isPrimary: true, width: 1, height: 1 };
  const fire = (Type, type, init) => el.dispatchEvent(new Type(type, { ...base, ...init }));
  fire(PointerEvent, 'pointerover', pointer);
  fire(PointerEvent, 'pointerenter', { ...pointer, bubbles: false, cancelable: false });
  fire(MouseEvent, 'mouseover', {});
  fire(MouseEvent, 'mouseenter', { bubbles: false, cancelable: false });
  fire(PointerEvent, 'pointermove', pointer);
  fire(MouseEvent, 'mousemove', {});
  return { ok: true };
})()`;

/// browser_hover: rest the agent's pointer on a snapshotted element, to open a
/// menu or tooltip that appears on hover. Found, scrolled into view and checked
/// the way a click is; nothing is pressed.
async function hoverElement(tabId, index, access) {
  const frame = await liveFrameForIndex(tabId, index, access);
  const found = await evaluateValue(tabId, CLICK_TARGET_JS(index), "hover failed", frame);
  if (!found.ok) throw new Error(found.reason || "hover failed");
  const target = describeTarget(index, found, frame);
  const point = await pointInPage(tabId, frame, found.x, found.y);
  if (point.why && !found.covered) {
    found.covered = true;
    found.why = point.why;
  }
  if (found.covered) {
    await evaluateValue(tabId, CLICK_PROBE_JS(true), "hover failed", frame).catch(() => {});
    throw new Error(
      `not hovered: ${target} cannot be reached — ${found.why}. ` +
        "Close or scroll away what is in front of it, then browser_snapshot again",
    );
  }
  const { x, y } = point;
  let route = "page-events";
  let why = found.why;
  if (found.reachable) {
    try {
      await send(tabId, "Input.dispatchMouseEvent", { type: "mouseMoved", x, y, button: "none", buttons: 0, pointerType: "mouse" });
      const seen = await hoverSeen(tabId, frame, "hover failed").catch(() => ({ gone: true }));
      if (seen.hover || seen.gone) route = "input";
      else why = "real input did not reach it";
    } finally {
      await evaluateValue(tabId, CLICK_PROBE_JS(true), "hover failed", frame).catch(() => {});
    }
  }
  if (route !== "input") {
    const fired = await evaluateValue(tabId, HOVER_EVENTS_JS(index), "hover failed", frame);
    if (!fired.ok) throw new Error(fired.reason || "hover failed");
  }
  const cursor = await paintCursor(tabId, x, y);
  await markTab(tabId);
  return { hovered: true, x, y, route, ...(route === "input" ? {} : { why }), target, cursor };
}

/// browser_hover at page coordinates (CSS pixels of the visible page).
async function hoverAt(tabId, x, y) {
  if (!Number.isFinite(x) || !Number.isFinite(y)) {
    throw new Error("provide either index (from browser_snapshot), or both x and y");
  }
  await send(tabId, "Input.dispatchMouseEvent", { type: "mouseMoved", x, y, button: "none", buttons: 0, pointerType: "mouse" });
  const cursor = await paintCursor(tabId, x, y);
  await markTab(tabId);
  return { hovered: true, x, y, route: "input", cursor };
}

async function finishBackspace(tabId, frame = undefined) {
  const res = await evaluateIn(tabId, frame, { expression: EDIT_FINISH_JS, returnByValue: true, userGesture: true });
  const edit = res?.result?.value || {};
  if (!edit.checked) return { pressed: "Backspace", note: "no text field has focus, so nothing was checked" };
  if (edit.handled) return { pressed: "Backspace", handledByPage: true };
  if (edit.edited) {
    return {
      pressed: "Backspace",
      ...(edit.fallback ? { note: "Chrome did not edit the field in this background tab, so the extension deleted the character itself" } : {}),
      ...(edit.note ? { note: edit.note } : {}),
    };
  }
  if (edit.note) return { pressed: "Backspace", note: edit.note };
  // Reporting success here let the next type append to text the agent meant
  // to remove.
  throw new Error(
    "Backspace reached the page but the focused field did not change — click the field with " +
      "browser_click and look at it with browser_snapshot before trying again",
  );
}

const SCREENSHOT_MAX_WIDTH = 1400;
const SCREENSHOT_QUALITY = 55;
/** The screencast that keeps a background tab drawn while it is captured. */
const SCREENCAST_HOLD = { format: "jpeg", quality: 1, maxWidth: 32, maxHeight: 32 };

/// Page.captureScreenshot, with a timeout that says what it means. A capture
/// changes nothing, so the generic "whether the action took effect is
/// unknown" advice does not apply; what helps is knowing that the page itself
/// may be fine and the tools that need no frame still work.
async function capture(tabId, params) {
  try {
    return await send(tabId, "Page.captureScreenshot", params);
  } catch (error) {
    const message = error?.message || "";
    if (!/^Page\.captureScreenshot timed out/.test(message)) throw error;
    const state = /\(Chrome reports the tab [^)]*\)/.exec(message)?.[0];
    throw new Error(
      `Chrome did not hand back a frame of this tab within ${DEBUGGER_TIMEOUT_MS / 1000} s` +
        `${state ? ` ${state}` : ""}. Chrome draws a tab it is not showing only when asked, and can ` +
        "be slow to under load. browser_snapshot and browser_read need no frame and still work; " +
        "browser_screenshot can be tried again. A JavaScript dialog that opened before the agent attached " +
        "also stops the page drawing; only the user can answer it in Chrome.",
    );
  }
}

/**
 * The part of the page the tab shows, as the user would see it if they
 * switched to it, frames included: Page.captureScreenshot renders the tab's
 * own compositor frame, so it works on a background tab, and never selects
 * the tab, raises its window or captures the screen (captureVisibleTab only
 * sees the tab in front). Focus emulation (see attach) keeps Chrome drawing
 * the tab. `maxWidth` scales the image down (0 keeps every pixel); the reply
 * gives the page's size in CSS pixels, the space browser_click's x and y use.
 */
async function screenshot(tabId, { format = "png", quality, maxWidth, fullPage = false, index, access } = {}) {
  if (format !== "png" && format !== "jpeg") throw new Error("format must be png or jpeg");
  if (quality !== undefined && (!Number.isInteger(quality) || quality < 1 || quality > 100)) {
    throw new Error("quality must be an integer from 1 to 100");
  }
  if (maxWidth !== undefined && (!Number.isInteger(maxWidth) || maxWidth < 0)) {
    throw new Error("max_width must be a whole number of pixels (0 keeps full resolution)");
  }
  const limit = Math.min(maxWidth ?? SCREENSHOT_MAX_WIDTH, 8000);
  let view;
  try {
    view = await evaluateValue(tabId,
      "({ width: innerWidth, height: innerHeight, x: scrollX, y: scrollY, dpr: devicePixelRatio, shown: document.visibilityState === 'visible'," +
        " pageWidth: Math.max(document.documentElement.scrollWidth, document.body ? document.body.scrollWidth : 0)," +
        " pageHeight: Math.max(document.documentElement.scrollHeight, document.body ? document.body.scrollHeight : 0) })",
      "could not measure the page");
  } catch (error) {
    if (!/^Runtime\.evaluate (timed out|was stopped)/.test(error?.message || "")) throw error;
    return screenshotUnanswered(tabId, { format, quality, limit });
  }
  if (!(view.width > 0 && view.height > 0)) throw new Error("the page has no size to capture");
  // A region beyond the viewport: the whole page, or one element. `area` is in
  // page coordinates; the reply's `clip` gives its top-left in the viewport.
  let area = null;
  if (index !== undefined) {
    const frame = await liveFrameForIndex(tabId, index, access);
    const found = await evaluateValue(tabId, ELEMENT_CENTRE_JS(index), "could not find the element", frame);
    if (!found.ok) throw new Error(found.reason);
    const corner = await pointInPage(tabId, frame, found.rect.left, found.rect.top);
    const now = await evaluateValue(tabId, "({ x: scrollX, y: scrollY })", "could not measure the page");
    view.x = now.x;
    view.y = now.y;
    if (!(found.rect.width >= 1 && found.rect.height >= 1)) throw new Error(`element ${index} has no size to capture`);
    area = { x: corner.x + now.x, y: corner.y + now.y, width: found.rect.width, height: Math.min(found.rect.height, 16000) };
  } else if (fullPage) {
    area = { x: 0, y: 0, width: Math.max(view.pageWidth || 0, view.width), height: Math.min(Math.max(view.pageHeight || 0, view.height), 16000) };
  }
  const box = area ?? { width: view.width, height: view.height };
  // Chrome captures device pixels; scale so the image is at most `limit` wide.
  const deviceWidth = box.width * (view.dpr || 1);
  const scale = limit > 0 && deviceWidth > limit ? limit / deviceWidth : 1;
  const params = {
    format,
    ...(format === "jpeg" ? { quality: quality ?? SCREENSHOT_QUALITY } : {}),
    ...(area ? { clip: { ...area, scale }, captureBeyondViewport: true }
      : scale < 1 ? { clip: { x: view.x, y: view.y, width: view.width, height: view.height, scale } } : {}),
  };
  // Focus emulation keeps the page running, but Chrome keeps no compositor
  // frame for a tab it is not showing, and Page.captureScreenshot waits for
  // one: measured on Chrome 151, the first capture of a background tab took
  // 7 to 11 s and every other one after it never answered (#79). A running
  // screencast holds the tab as captured, so Chrome keeps drawing it, and each
  // capture then answered in about 0.2 s. Its frames are tiny and nobody acks
  // them, so Chrome sends one or two and waits; it ends with the capture.
  const cast = await send(tabId, "Page.startScreencast", SCREENCAST_HOLD).then(() => true, () => false);
  let res;
  try {
    res = await capture(tabId, params);
    // A tab Chrome is not drawing hands back its last frame, or none; ask once
    // more for it to be shown (#63) and capture again.
    if (!res?.data && await redraw(tabId)) res = await capture(tabId, params);
  } finally {
    if (cast) await send(tabId, "Page.stopScreencast").catch(() => {});
  }
  if (!res?.data) throw new Error(`Chrome returned no image for tab ${tabId}. ${NOT_DRAWN_NOTE}`);
  return {
    data: res.data,
    mimeType: format === "jpeg" ? "image/jpeg" : "image/png",
    width: Math.round(deviceWidth * scale),
    height: Math.round(box.height * (view.dpr || 1) * scale),
    cssWidth: box.width,
    cssHeight: box.height,
    ...(area ? { clip: { x: Math.round(area.x - view.x), y: Math.round(area.y - view.y) } } : {}),
    ...(fullPage && (view.pageHeight || 0) > 16000 ? { cut: `the page is ${view.pageHeight} CSS px tall; the capture stops at 16000` } : {}),
    scrollX: Math.round(view.x),
    scrollY: Math.round(view.y),
    ...(view.shown ? {} : { note: NOT_DRAWN_NOTE }),
  };
}

/** How long copying the shown tab from its window may take. */
const WINDOW_CAPTURE_TIMEOUT_MS = 3000;

/**
 * A screenshot of a page that does not answer (#100): its renderer is stuck
 * in a script, or busy loading. It cannot be measured, but a picture is what
 * tells a hung page from a dialog or a slow load, and snapshots and reads
 * time out the same way, so this is the one look the agent gets. Nothing here
 * runs in the page. When the tab is the one its window already shows, Chrome
 * copies it from the window (captureVisibleTab never selects a tab or raises a
 * window, and covers only the tab in front); otherwise, or when that fails,
 * the tab is captured as usual but without the clip, which needs the page's
 * measurements. The page's size then comes from Chrome's tab and zoom, and the
 * image's from its own header.
 */
async function screenshotUnanswered(tabId, { format, quality, limit }) {
  const tab = await withDeadline(chrome.tabs.get(tabId), "tab lookup").catch(() => null);
  const state = tab
    ? ` (Chrome reports the tab ${tab.discarded ? "discarded" : tab.frozen ? "frozen" : tab.status || "open"})`
    : "";
  const options = { format, ...(format === "jpeg" ? { quality: quality ?? SCREENSHOT_QUALITY } : {}) };
  const failures = [];
  let data = null;
  let via = "";
  if (tab?.active) {
    try {
      const url = await withDeadline(chrome.tabs.captureVisibleTab(tab.windowId, options), "copying it from its window",
        WINDOW_CAPTURE_TIMEOUT_MS);
      data = String(url || "").replace(/^data:[^,]*,/, "") || null;
      via = "copied from its Chrome window";
      if (!data) failures.push("its window gave no image");
    } catch (error) {
      failures.push(error?.message || "copying it from its window failed");
    }
  } else {
    failures.push("it is not the tab its window shows, so it cannot be copied from the window without selecting it");
  }
  if (!data) {
    const cast = await send(tabId, "Page.startScreencast", SCREENCAST_HOLD).then(() => true, () => false);
    try {
      data = (await send(tabId, "Page.captureScreenshot", options))?.data || null;
      via = "the last frame Chrome drew of it";
      if (!data) failures.push("Chrome had no frame of it");
    } catch (error) {
      failures.push(/^Page\.captureScreenshot timed out/.test(error?.message || "")
        ? `Chrome handed back no frame within ${DEBUGGER_TIMEOUT_MS / 1000} s`
        : (error?.message || "Chrome could not capture it").split(". ")[0]);
    } finally {
      // Not awaited: a page that does not answer may hold this up too.
      if (cast) send(tabId, "Page.stopScreencast").catch(() => {});
    }
  }
  if (!data) {
    throw new Error(
      `The page in tab ${tabId} is not answering: it ran no script within ${DEBUGGER_TIMEOUT_MS / 1000} s${state}, ` +
        `and no picture of it could be taken either (${failures.join("; ")}). browser_snapshot, browser_read and ` +
        "anything that acts on the page need it to answer, so they time out the same way until it does. Its renderer " +
        "may be stuck in a script or still starting a load. browser_list_tabs and browser_page_errors read Chrome's " +
        "side and still work. Wait and try again, or open the address in a new tab; tabs of one site can share a stuck " +
        "renderer, which closing them frees. A JavaScript dialog that opened before the agent attached to the tab also " +
        "stops the page; only the user can answer it in Chrome.",
    );
  }
  const mimeType = format === "jpeg" ? "image/jpeg" : "image/png";
  let size = imageSize(data);
  if (limit > 0 && size && size.width > limit) {
    const scaled = await scaleImage(data, mimeType, limit / size.width, options.quality).catch(() => null);
    if (scaled) ({ data, size } = scaled);
  }
  const zoom = (await withDeadline(chrome.tabs.getZoom(tabId), "zoom lookup").catch(() => 1)) || 1;
  const page = tab?.width > 0 && tab?.height > 0 ? { cssWidth: tab.width / zoom, cssHeight: tab.height / zoom } : {};
  return {
    data,
    mimeType,
    ...(size ? { width: size.width, height: size.height } : {}),
    ...page,
    note:
      `the page did not answer within ${DEBUGGER_TIMEOUT_MS / 1000} s${state}, so this picture is ${via}, taken ` +
      "without it: the page size is Chrome's size for the tab and the scroll position is unknown. browser_snapshot, " +
      "browser_read and anything that acts on the page need it to answer and will time out until it does.",
  };
}

/// An image's size in pixels from its PNG or JPEG header, or null.
function imageSize(base64) {
  let bytes;
  try {
    bytes = Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
  } catch {
    return null;
  }
  const at = (i) => (bytes[i] << 8) | bytes[i + 1];
  if (bytes[0] === 0x89 && bytes[1] === 0x50 && bytes.length >= 24) {
    const word = (i) => ((bytes[i] << 24) >>> 0) + (at(i + 1) << 8) + bytes[i + 3];
    return { width: word(16), height: word(20) };
  }
  if (bytes[0] === 0xff && bytes[1] === 0xd8) {
    for (let i = 2; i + 9 < bytes.length;) {
      if (bytes[i] !== 0xff) return null;
      const marker = bytes[i + 1];
      if (marker === 0xff) { i += 1; continue; }
      // Start-of-frame markers carry the size; C4, C8 and CC are not frames.
      if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
        return { width: at(i + 7), height: at(i + 5) };
      }
      i += 2 + at(i + 2);
    }
  }
  return null;
}

/// The image scaled by `factor`, where the worker can draw (OffscreenCanvas);
/// null where it cannot, and the caller keeps the full image.
async function scaleImage(base64, mimeType, factor, quality) {
  if (typeof OffscreenCanvas !== "function" || typeof createImageBitmap !== "function") return null;
  const source = await createImageBitmap(new Blob([Uint8Array.from(atob(base64), (c) => c.charCodeAt(0))], { type: mimeType }));
  const width = Math.max(1, Math.round(source.width * factor));
  const height = Math.max(1, Math.round(source.height * factor));
  const canvas = new OffscreenCanvas(width, height);
  canvas.getContext("2d").drawImage(source, 0, 0, width, height);
  source.close?.();
  const blob = await canvas.convertToBlob({ type: mimeType, ...(mimeType === "image/jpeg" ? { quality: (quality ?? SCREENSHOT_QUALITY) / 100 } : {}) });
  const out = new Uint8Array(await blob.arrayBuffer());
  let binary = "";
  for (let i = 0; i < out.length; i += 0x8000) binary += String.fromCharCode(...out.subarray(i, i + 0x8000));
  return { data: btoa(binary), size: { width, height } };
}

// ── attaching files ─────────────────────────────────────────────────────────

/** How many files one browser_upload_file call may attach. */
const UPLOAD_MAX_FILES = 50;
/** DevTools object group for the input's handle, released after every upload. */
const UPLOAD_GROUP = "cu-upload";

/**
 * The file input a snapshot index names, inside the page. Exactly two things
 * stand for one: the input itself (snapshots list it as input[file], hidden
 * or not), and a <label> whose control is one, since sites hide the input
 * behind a styled label. Anything else is refused, a button that opens the
 * picker from script included: nothing ties it to an input, and pressing it
 * would open the native picker. When it holds one listed file input, the
 * refusal names that input's index.
 */
function fileInputTargetInPage(index, dom) {
  const found = dom.byIndex(index);
  if (!found) return { reason: `element ${index} is no longer on the page — call browser_snapshot again` };
  const isFile = (node) => !!node && node.tagName === "INPUT" && node.type === "file";
  if (isFile(found)) return { el: found, via: "input" };
  if (found.tagName === "LABEL" && isFile(found.control)) return { el: found.control, via: "label" };
  const tag = found.tagName.toLowerCase() + (found.tagName === "INPUT" ? "[" + found.type + "]" : "");
  const inner = dom.queryAll(found, "input[type=file]").filter((input) => input.hasAttribute("data-cu-idx"));
  const hint = inner.length === 1 ? ` (it holds file input [${inner[0].getAttribute("data-cu-idx")}]: pass that index)` : "";
  return { reason: `element ${index} is ${tag}, not a file input or a label for one${hint}` };
}

/// The input as a DevTools object, or why the index names none. Run with
/// returnByValue off, so the element comes back as a handle, not a copy. What
/// the index named (the input, or its label) and that element's name are left
/// on the input for fileInputInfoInPage.
const UPLOAD_TARGET_JS = (index) => `(() => {
  const dom = (${pageDomInPage.toString()})();
  const target = (${fileInputTargetInPage.toString()})(${index}, dom);
  if (!target.el) return String(target.reason);
  const named = target.via === 'label' ? dom.byIndex(${index}) : target.el;
  target.el.__cuUploadTarget = { via: target.via, label: (${controlLabelInPage.toString()})(named, dom, false) ||
    (target.via === 'label' ? named.innerText : '') || target.el.getAttribute('name') || '' };
  return target.el;
})()`;

/// Called on the input (`this`): what it is, and a watch for the input and
/// change events Chrome fires when its files are set, so the reply can say
/// whether the page saw them. The watch also notes the files the input held
/// when each event fired: sites that upload as soon as files are picked
/// (GitHub's comment box) read them in their handler and then empty or
/// replace the input, so what it holds afterwards is not what the page got.
/// It listens on the window in the capture phase, ahead of the page's own
/// handlers, so it sees the files before a handler takes them away.
function fileInputInfoInPage() {
  const el = this;
  const target = el.__cuUploadTarget || { via: "input", label: "" };
  delete el.__cuUploadTarget;
  el.__cuUploadSeen?.done();
  const seen = { input: false, change: false, received: null };
  const listener = (e) => {
    if (e.target !== el) return;
    seen[e.type] = true;
    const names = Array.from(el.files || [], (file) => file.name);
    if (seen.received === null || names.length > seen.received.length) seen.received = names;
  };
  // The input itself too: from inside a shadow root the window sees the
  // event retargeted to the host.
  const win = el.ownerDocument?.defaultView || window;
  for (const node of [win, el]) {
    node.addEventListener("input", listener, true);
    node.addEventListener("change", listener, true);
  }
  seen.done = () => {
    for (const node of [win, el]) {
      node.removeEventListener("input", listener, true);
      node.removeEventListener("change", listener, true);
    }
  };
  el.__cuUploadSeen = seen;
  return {
    via: target.via,
    label: String(target.label || "").replace(/\s+/g, " ").trim().slice(0, 60),
    multiple: el.multiple,
    disabled: el.matches(":disabled"),
    folder: el.webkitdirectory === true,
  };
}

/// Called on the input after its files were set: what it holds now, read
/// back from the input rather than assumed, the events the page got, the
/// files it held when they fired, and whether the page has since taken the
/// input out of the document (replaced it with a fresh one).
function fileInputFilesInPage() {
  const el = this;
  const seen = el.__cuUploadSeen;
  seen?.done();
  delete el.__cuUploadSeen;
  return {
    names: Array.from(el.files || [], (file) => file.name),
    input: seen?.input === true,
    change: seen?.change === true,
    received: Array.isArray(seen?.received) ? seen.received : [],
    connected: el.isConnected,
  };
}

/// Attach local files to a file input by its snapshot index, the way Chrome
/// does when a person picks them: DOM.setFileInputFiles on the input, which
/// fires its input and change events. No picker opens, the tab is not
/// selected and no OS input is sent, and the form is never submitted: the
/// files are only staged in the input. The paths are on the machine running
/// Chrome; the server checked they are regular files before sending them.
async function uploadFiles(tabId, index, paths, access) {
  // The index is spliced into the script that runs in the page, so only a
  // plain snapshot index may reach it.
  if (!Number.isInteger(index) || index < 0) {
    throw new Error("index must be an element index from browser_snapshot");
  }
  if (!Array.isArray(paths) || paths.length === 0 || paths.length > UPLOAD_MAX_FILES ||
      paths.some((path) => typeof path !== "string" || !path)) {
    throw new Error(`paths must list 1 to ${UPLOAD_MAX_FILES} absolute file paths`);
  }
  const frame = await liveFrameForIndex(tabId, index, access);
  // A frame from another site has its own session, and the input's handle
  // belongs to it.
  const session = frame?.session;
  try {
    const found = await evaluateIn(tabId, frame, {
      expression: UPLOAD_TARGET_JS(index), returnByValue: false, objectGroup: UPLOAD_GROUP,
    });
    if (found?.exceptionDetails) throw new Error(found.exceptionDetails.text || "upload failed");
    const handle = found?.result;
    if (handle?.type === "string") throw new Error(`not attached: ${handle.value}`);
    if (handle?.subtype !== "node" || !handle.objectId) throw new Error("upload failed: the page returned no element");
    const call = async (fn) => {
      const res = await send(tabId, "Runtime.callFunctionOn", {
        objectId: handle.objectId, functionDeclaration: fn.toString(), returnByValue: true,
      }, session);
      if (res?.exceptionDetails) throw new Error(res.exceptionDetails.text || "upload failed");
      return res?.result?.value || {};
    };
    const info = await call(fileInputInfoInPage);
    const inFrame = frame ? ` in frame "${frame.name || "frame"}"` : "";
    const target = (info.via === "label"
      ? `the file input of [${index}] label${info.label ? ` "${info.label}"` : ""}`
      : describeTarget(index, { tag: "input[file]", label: info.label })) + inFrame;
    const refusal = info.disabled ? "is disabled"
      : info.folder ? "picks a folder (webkitdirectory), not files"
      : paths.length > 1 && !info.multiple
      ? `takes one file (it has no multiple attribute) and ${paths.length} were given; pass one path`
      : null;
    if (refusal) {
      await call(fileInputFilesInPage).catch(() => {});
      throw new Error(`not attached: ${target} ${refusal}. Nothing was changed`);
    }
    await send(tabId, "DOM.setFileInputFiles", { files: paths, objectId: handle.objectId }, session);
    const after = await call(fileInputFilesInPage);
    await markTab(tabId);
    const files = after.names || [];
    const received = Array.isArray(after.received) ? after.received : [];
    // The page got files in its events and then emptied the input or swapped
    // it for a new one: what sites that upload at once do. The files went to
    // the page's handler, and an upload has likely started. A replaced input
    // can still hold its files, out of the document where nothing reads them.
    const taken = received.length === 0 ? null
      : after.connected === false ? "replaced"
      : received.length > files.length ? "cleared"
      : null;
    return {
      attached: true,
      target,
      files,
      count: files.length,
      received,
      taken,
      events: { input: after.input === true, change: after.change === true },
    };
  } finally {
    try {
      await send(tabId, "Runtime.releaseObjectGroup", { objectGroup: UPLOAD_GROUP }, session);
    } catch {
      // The page navigated or closed; its objects went with it.
    }
  }
}

/// Back, forward or reload. The page history entry is looked up first so the
/// user's site rules are checked against where the tab is going, not after.
async function moveInHistory(clientId, p, action) {
  const tabId = p.tabId;
  if (action === "reload") {
    await checkTab(clientId, tabId, p.sites, "open");
    const tab = await chrome.tabs.get(tabId);
    await chrome.tabs.reload(tabId);
    return { tabId, url: tab.url, action, text: `reloaded tab ${tabId} (${redactUrl(tab.url)})` };
  }
  const history = await send(tabId, "Page.getNavigationHistory");
  const step = action === "back" ? -1 : 1;
  const entry = history?.entries?.[history.currentIndex + step];
  if (!entry) {
    throw new Error(`tab ${tabId} has no ${action === "back" ? "earlier" : "later"} page in its history; nothing changed`);
  }
  await checkSite(clientId, entry.url, p.sites, "open");
  await send(tabId, "Page.navigateToHistoryEntry", { entryId: entry.id });
  return { tabId, url: entry.url, action, text: `went ${action} in tab ${tabId} to ${redactUrl(entry.url)}${entry.title ? ` ("${entry.title.slice(0, 80)}")` : ""}` };
}

// ── "the agent is using this tab" indicator ─────────────────────────────────
//
// Toolbar icon = MT logo (manifest icons/). Tab favicon = the site's own icon,
// dimmed, under the Computer Use cursor — composited into one SVG so the strip
// still says *which site* a tab is while saying the agent is holding it.
//
// An extension cannot set a tab's favicon directly, but it can replace the
// page's icon link, which is what Chrome renders in the tab strip. Pages
// rewrite their own favicon (YouTube does it for notifications), so this is
// re-applied on group join, load, favicon changes, and after each interaction.
//
// Both layers are inlined as data URLs. An SVG used as an image renders in
// secure static mode and fetches nothing external, so an <image href> pointing
// at the extension or at the site's server would come out blank.

/**
 * Ink box of the pointer inside icons/cursor-224.png. The art is mostly glow,
 * and Chrome scales the whole canvas into 16px: cropping to the arrow is the
 * difference between a recognisable pointer and four grey pixels.
 */
const CURSOR_CROP = { canvas: 224, x: 105, y: 108, size: 58 };
/** Lets us recognise our own badge when Chrome hands it back as favIconUrl. */
const BADGE_MARK = "agent-favicon-badge";
/** tabId → { pageUrl, icon }: the site's real icon, kept behind the badge. */
const siteFavicons = new Map();
/** icons/cursor-224.png inlined once per service-worker life. */
let cursorInlined = null;

async function toDataUrl(href) {
  if (href.startsWith("data:")) return href;
  try {
    // A site that never finishes serving its icon must not hold the task (#56).
    const res = await fetch(href, { signal: AbortSignal.timeout(3000) });
    if (!res.ok) return null;
    const bytes = new Uint8Array(await res.arrayBuffer());
    let binary = "";
    for (const byte of bytes) binary += String.fromCharCode(byte);
    return `data:${res.headers.get("content-type") || "image/png"};base64,${btoa(binary)}`;
  } catch {
    // Blocked host, offline, or a favicon the page never actually serves.
    return null;
  }
}

function inlineCursor() {
  cursorInlined ??= toDataUrl(chrome.runtime.getURL("icons/cursor-224.png"));
  return cursorInlined;
}

function isBadge(href) {
  return (
    typeof href === "string" &&
    href.startsWith("data:image/svg+xml,") &&
    decodeURIComponent(href).includes(BADGE_MARK)
  );
}

/// The site icon to draw under the pointer. Once badged, the tab reports our
/// own SVG as its favicon, so re-reading it would nest the badge in itself on
/// every re-apply; the cached original stands in until the page navigates.
async function siteFavicon(tabId) {
  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch {
    return null;
  }
  const cached = siteFavicons.get(tabId);
  if (cached && cached.pageUrl === tab.url) return cached.icon;
  if (!tab.favIconUrl || isBadge(tab.favIconUrl)) return cached?.icon ?? null;
  const icon = await toDataUrl(tab.favIconUrl);
  siteFavicons.set(tabId, { pageUrl: tab.url, icon });
  return icon;
}

function escapeAttribute(value) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll('"', "&quot;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

function badgeHref(cursor, site) {
  const scale = 32 / CURSOR_CROP.size;
  const size = (CURSOR_CROP.canvas * scale).toFixed(2);
  const layers = site
    ? [`<image href="${escapeAttribute(site)}" width="32" height="32" opacity="0.3"/>`]
    : [];
  layers.push(
    `<image href="${escapeAttribute(cursor)}" x="${(-CURSOR_CROP.x * scale).toFixed(2)}" y="${(-CURSOR_CROP.y * scale).toFixed(2)}" width="${size}" height="${size}"/>`,
  );
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" data-badge="${BADGE_MARK}" width="32" height="32" viewBox="0 0 32 32">${layers.join("")}</svg>`;
  return `data:image/svg+xml,${encodeURIComponent(svg)}`;
}

function applyFavicon(badge) {
  const links = Array.from(
    document.querySelectorAll("link[rel~='icon'], link[rel='shortcut icon']"),
  );
  if (links.length === 0) {
    const link = document.createElement("link");
    link.rel = "icon";
    link.dataset.agentFaviconAdded = "true";
    (document.head ?? document.documentElement).appendChild(link);
    links.push(link);
  }
  for (const link of links) {
    // Already wearing this exact badge: leaving it alone stops the favicon
    // listener that brought us here from re-triggering on our own write.
    if (link.getAttribute("href") === badge) continue;
    // Remember the real icon once: a re-apply must not record the badge as it.
    if (link.dataset.agentFaviconBadge !== "true") {
      link.dataset.agentFaviconOriginal = link.getAttribute("href") ?? "";
      link.dataset.agentFaviconBadge = "true";
    }
    link.href = badge;
  }
}

function restoreFavicon() {
  for (const link of document.querySelectorAll("link[data-agent-favicon-badge='true']")) {
    if (link.dataset.agentFaviconAdded === "true") {
      link.remove();
      continue;
    }
    const original = link.dataset.agentFaviconOriginal;
    delete link.dataset.agentFaviconBadge;
    delete link.dataset.agentFaviconOriginal;
    if (original) link.href = original;
    else link.removeAttribute("href");
  }
}

async function markTab(tabId) {
  // A page paused behind a dialog cannot run the badge script either.
  if (dialogs.has(tabId)) return;
  try {
    // Decorative, and it runs after every action: a page too busy to take the
    // badge script must not hold the task's queue behind it (#56).
    const [cursor, site] = await withDeadline(Promise.all([inlineCursor(), siteFavicon(tabId)]), "favicon", 4000);
    if (!cursor) return;
    await withDeadline(chrome.scripting.executeScript({
      target: { tabId },
      func: applyFavicon,
      args: [badgeHref(cursor, site)],
    }), "favicon badge", 2000);
  } catch {
    // Chrome's own pages (chrome://, the Web Store) refuse injection; the tab
    // still works, it just cannot show the badge.
  }
}

/// Put the site's own icon back, for a tab that leaves the agent group but
/// stays open.
async function unmarkTab(tabId) {
  siteFavicons.delete(tabId);
  try {
    await withDeadline(chrome.scripting.executeScript({ target: { tabId }, func: restoreFavicon }), "favicon", 2000);
  } catch {
    // Same injection limits as markTab; the tab is being let go either way.
  }
}

// ── reading, settling, credentials, site rules ──────────────────────────────

const sleep = (ms) => new Promise((resume) => setTimeout(resume, ms));

/** Validate the wait contract before an action can have side effects. */
function validateReadiness(p, action = false) {
  const waits = [["waitForSelector", "wait_for_selector"], ["waitForText", "wait_for_text"], ["waitForTextGone", "wait_for_text_gone"]]
    .filter(([key]) => p[key] !== undefined);
  if (!waits.length && p.waitTimeoutMs === undefined) return;
  if (waits.length > 1) throw new Error("give only one of wait_for_selector, wait_for_text and wait_for_text_gone");
  const [key, name] = waits[0] ?? ["waitForSelector", "wait_for_selector"];
  if (key === "waitForSelector") {
    if (typeof p.waitForSelector !== "string" || !p.waitForSelector.trim() || p.waitForSelector.length > 2000) {
      throw new Error("wait_for_selector must be a nonempty CSS selector (at most 2000 characters)");
    }
    if (testsValueAttribute(p.waitForSelector)) {
      throw new Error("wait_for_selector cannot test an element's value attribute");
    }
  } else if (typeof p[key] !== "string" || !p[key].trim() || p[key].length > 500) {
    throw new Error(`${name} must be nonempty text of at most 500 characters`);
  }
  if (action && p.returnState !== true) throw new Error(`${name} requires return_state=true on actions`);
  if (p.waitTimeoutMs !== undefined && (!Number.isInteger(p.waitTimeoutMs) || p.waitTimeoutMs < 0 || p.waitTimeoutMs > 10000)) {
    throw new Error("wait_timeout_ms must be an integer from 0 to 10000");
  }
}

/**
 * Whether a selector reads the `value` attribute. React mirrors a controlled
 * input's value into it, password fields included, so a wait on
 * `input[type=password][value^="a"]` would answer met/timeout one guessed
 * character at a time — the password the agent is never meant to see.
 * Escapes and comments are undone first, so `[\76 alue]` is caught too.
 */
function testsValueAttribute(selector) {
  const plain = selector
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/\\([0-9a-fA-F]{1,6})[ \t\n\r\f]?/g, (_, hex) => {
      const code = parseInt(hex, 16);
      return code > 0 && code <= 0x10ffff ? String.fromCodePoint(code) : "\ufffd";
    })
    .replace(/\\([\s\S])/g, "$1");
  return /\[\s*(?:[\w*-]*\|)?value\s*(?:[~|^$*]?=|\])/i.test(plain);
}

/**
 * A visible match in the top-level document or an open shadow root inside it,
 * not arbitrary application readiness. A selector is matched within each
 * root, so it cannot name a host and something in its shadow tree at once.
 * Child frames are searched separately (see probeFrames).
 */
function visibleSelectorInPage(selector, visible, dom) {
  let matches;
  try {
    matches = dom.queryAll(document, selector);
  } catch {
    return { error: "invalid CSS selector" };
  }
  // Not some(visible): its other arguments would be taken for `why` and `seen`.
  if (matches.some((el) => visible(el))) return { met: true };
  return { met: false, shown: document.visibilityState === "visible" };
}

/**
 * Evaluate `expression` in the tab's frames: met in the first frame whose
 * answer has `key` true (with its name), else how many frames could not be
 * searched (gone, or not allowed by the user's site rules).
 */
async function probeFrames(p, expression, key) {
  if (!(await hasChildFrames(p.tabId))) return { met: false, unread: 0 };
  let unread = 0;
  for (const frame of await tabFrames(p.tabId)) {
    if (frame.main) continue;
    if (!frameAllowed(p, frame.url)) {
      unread++;
      continue;
    }
    try {
      const res = await evaluateIn(p.tabId, frame, { expression, returnByValue: true });
      if (res?.result?.value?.[key] === true) return { met: true, frame: await nameOfFrame(p.tabId, frame) };
    } catch (error) {
      if (error?.dialog) throw error;
      unread++;
    }
  }
  return { met: false, unread };
}

/** Poll an explicit condition, including delayed same-document rendering. */
async function waitForReadiness(p) {
  validateReadiness(p);
  if (p.waitForSelector === undefined) return waitForTextReadiness(p);
  const start = Date.now();
  const deadline = start + (p.waitTimeoutMs ?? 8000);
  const outcome = (status, extra = {}) => ({
    status, condition: "visible_selector", selector: p.waitForSelector,
    elapsedMs: Date.now() - start, ...extra,
  });
  const expression = `(${visibleSelectorInPage.toString()})(${JSON.stringify(p.waitForSelector)}, ${isElementVisibleInPage.toString()}, (${pageDomInPage.toString()})())`;
  let redrawn = false;
  while (true) {
    // Recheck on every observation: the action or a redirect may leave the
    // allowed site during the wait. Never evaluate selectors on a blocked page.
    await checkTab(requireClientId(p), p.tabId, p.sites, "read");
    // An explicit DOM condition is independent of document/resource loading.
    // In particular, a slow image must not hide an already-rendered dialog.
    let res;
    try {
      res = await send(p.tabId, "Runtime.evaluate", { expression, returnByValue: true });
    } catch (error) {
      // Nothing renders while a dialog is open; waiting longer cannot help.
      if (error?.dialog) {
        return outcome("error", { error: `the page is paused behind JavaScript ${error.dialog.type} dialog ${error.dialog.id}` });
      }
      // A navigation committing mid-wait destroys the execution context; the
      // new document is the one to observe, so poll again until the deadline.
      if (Date.now() >= deadline) return outcome("error", { error: error.message || "evaluate failed" });
      await sleep(Math.min(100, deadline - Date.now()));
      continue;
    }
    if (res?.exceptionDetails) return outcome("error", { error: res.exceptionDetails.text || "evaluate failed" });
    const value = res?.result?.value;
    if (value?.error) return outcome("error", { error: value.error });
    if (value?.met === true) return outcome("met");
    // Not on the page itself: a support chat or an embedded form renders in
    // a frame, which is its own document.
    let inFrames = { met: false, unread: 0 };
    try {
      inFrames = await probeFrames(p, expression, "met");
    } catch (error) {
      if (error?.dialog) {
        return outcome("error", { error: `the page is paused behind JavaScript ${error.dialog.type} dialog ${error.dialog.id}` });
      }
    }
    if (inFrames.met) return outcome("met", { frame: inFrames.frame });
    // Nothing waiting for a frame runs on a page Chrome is not drawing; ask
    // once more for it to be shown, then keep polling (#63).
    if (value?.shown === false && !redrawn && Date.now() < deadline) {
      redrawn = true;
      await redraw(p.tabId);
      continue;
    }
    if (Date.now() >= deadline) {
      return outcome("timeout", {
        ...(inFrames.unread ? { frames: inFrames.unread } : {}),
        ...(value?.shown === false ? { note: NOT_DRAWN_NOTE } : {}),
      });
    }
    await sleep(Math.min(100, deadline - Date.now()));
  }
}

/** Navigation settling is only a heuristic; tab.complete says nothing about SPAs. */
async function settle(tabId, pauseMs = 350, loadBudgetMs = 8000) {
  const start = Date.now();
  await sleep(pauseMs);
  const deadline = Date.now() + loadBudgetMs;
  while (true) {
    const tab = await chrome.tabs.get(tabId);
    if (tab.status !== "loading") return { status: "not_requested", condition: "document_load", elapsedMs: Date.now() - start };
    if (Date.now() >= deadline) return { status: "timeout", condition: "document_load", elapsedMs: Date.now() - start };
    await sleep(Math.min(150, deadline - Date.now()));
  }
}

/** tabId → the settle its last click started, until it is over. */
const clickSettles = new Map();

/**
 * A click answers once its press has landed, before the page has had time to
 * react. Settle in the meantime, so whatever is done next in the tab waits only
 * for what is left of it: the usual pause and, as a background tab draws about
 * once a second, the frame in which the page shows what the click changed.
 */
function settleAfterClick(tabId) {
  const settled = Promise.all([settle(tabId, 350, 550), nextFrames(tabId, 1100, 1)]).catch(() => {}).then(() => {
    if (clickSettles.get(tabId) === settled) clickSettles.delete(tabId);
  });
  clickSettles.set(tabId, settled);
}

/** Wait for the tab's last click to settle. A dialog pauses the page, so it ends the wait. */
async function clickSettled(tabId) {
  const settling = clickSettles.get(tabId);
  if (settling && !dialogs.has(tabId)) await whileNoDialog(tabId, settling).catch(() => {});
}

/** Attach current state and separate action success from readiness/timeout. */
async function withState(p, result) {
  // A dialog the page opened just after the action returned still pauses it.
  const pending = dialogs.get(p.tabId);
  if (pending && !result?.jsDialog) result = openedDialog(pending, result);
  if (p.returnState !== true) return result;
  // Not before the page has reacted to a click: text it is about to show can
  // still be missing, which would meet a wait for that text to go.
  if (hasWait(p)) await clickSettled(p.tabId);
  const [readiness] = await Promise.all([hasWait(p) ? waitForReadiness(p) : settle(p.tabId), clickSettled(p.tabId)]);
  await checkTab(requireClientId(p), p.tabId, p.sites, "read");
  return { ...result, readiness, snapshot: await snapshot(p.tabId, { access: p }) };
}

/**
 * The page's readable text, run inside the page. Headings are marked with `#`
 * so the model can see the structure; everything else is innerText, which
 * respects CSS visibility and includes content scrolled out of view.
 */
function readPageInPage(includeLinks, dom) {
  const root = document.body;
  const out = { title: document.title, url: location.href, text: "", links: [] };
  if (!root) return out;
  const heads = new Map();
  for (const h of dom.queryAll(root, "h1,h2,h3,h4,h5,h6")) {
    const t = (h.innerText || "").replace(/\s+/g, " ").trim();
    if (t && !heads.has(t)) heads.set(t, Number(h.tagName[1]));
  }
  // innerText stops at shadow roots, so a web component's own text (a dialog
  // rendered inside one) follows the page's: one block per open shadow root,
  // from its rendered children only (a hidden one's innerText is its source).
  const blocks = [root.innerText || ""];
  for (const host of dom.queryAll(root, "*")) {
    if (!host.shadowRoot) continue;
    const shown = [...host.shadowRoot.children].filter((child) =>
      child.checkVisibility ? child.checkVisibility() : child.getClientRects().length > 0);
    const text = shown.map((child) => child.innerText || "").join("\n").trim();
    if (text) blocks.push(text);
  }
  const lines = [];
  for (const raw of blocks.join("\n\n").split("\n")) {
    const line = raw.replace(/[ \t ]+/g, " ").trim();
    if (!line) {
      if (lines.length && lines[lines.length - 1] !== "") lines.push("");
      continue;
    }
    const level = heads.get(line);
    lines.push(level ? "#".repeat(level) + " " + line : line);
  }
  out.text = lines.join("\n").trim();
  out.shown = document.visibilityState === "visible";
  // No shown text: count the text the page holds but does not show (hidden
  // by CSS), so an empty read can say the page is not empty.
  if (!out.text) {
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
      acceptNode: (node) => node.parentElement?.closest("script,style,noscript,template")
        ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT,
    });
    let held = 0;
    for (let node = walker.nextNode(); node && held < 1e6; node = walker.nextNode()) held += node.data.trim().length;
    if (held) out.unshown = held;
  }
  if (includeLinks) {
    const seen = new Set();
    for (const a of dom.queryAll(root, "a[href]")) {
      const href = a.href;
      if (!/^https?:/.test(href) || seen.has(href)) continue;
      const label = (a.innerText || a.getAttribute("aria-label") || "").replace(/\s+/g, " ").trim().slice(0, 90);
      if (!label) continue;
      seen.add(href);
      out.links.push({ text: label, href });
      if (out.links.length >= 150) break;
    }
  }
  return out;
}

/**
 * Keep the lines that mention `query`, each with its neighbours and the
 * nearest heading above it, so a match still says which section it is from.
 */
function focusText(text, query) {
  const needle = query.trim().toLowerCase();
  const lines = text.split("\n");
  const keep = new Set();
  let matches = 0;
  lines.forEach((line, index) => {
    if (!line.toLowerCase().includes(needle)) return;
    matches++;
    for (let j = index - 1; j <= index + 1; j++) if (j >= 0 && j < lines.length) keep.add(j);
    for (let j = index - 1; j >= 0; j--) {
      if (lines[j].startsWith("#")) {
        keep.add(j);
        break;
      }
    }
  });
  const out = [];
  let last = -2;
  for (const index of [...keep].sort((a, b) => a - b)) {
    if (index !== last + 1 && out.length) out.push("…");
    if (lines[index] !== "" || (out.length && out[out.length - 1] !== "…")) out.push(lines[index]);
    last = index;
  }
  return { text: out.join("\n").trim(), matches };
}

const READ_DEFAULT_CHARS = 20000;
const READ_MAX_CHARS = 200000;

/**
 * The text of each shown frame the user's site rules allow, in document
 * order, read the way the page is. `unread` counts the shown frames that
 * could not be read (gone mid-read, or not allowed).
 */
async function frameTexts(tabId, includeLinks, access) {
  if (!(await hasChildFrames(tabId))) return { sections: [], unread: 0 };
  let frames;
  try {
    frames = await placedFrames(tabId);
  } catch {
    return { sections: [], unread: 0 };
  }
  const sections = [];
  let unread = 0;
  for (const frame of frames) {
    if (frame.main || (!frame.reachable && !frame.unknown)) continue;
    if (!frame.reachable || !frameAllowed(access, frame.url)) {
      unread++;
      continue;
    }
    try {
      const res = await evaluateIn(tabId, frame, {
        expression: `(${readPageInPage.toString()})(${includeLinks === true}, (${pageDomInPage.toString()})())`,
        returnByValue: true,
      });
      if (res?.exceptionDetails) throw new Error("unreadable");
      const value = res?.result?.value || {};
      if (value.text) sections.push({ name: frameName(frame, value.title), text: value.text, links: value.links || [] });
    } catch {
      unread++;
    }
  }
  return { sections, unread };
}

async function readPage(tabId, { query, maxChars, offset, includeLinks, access } = {}) {
  const take = async () => {
    const res = await send(tabId, "Runtime.evaluate", {
      expression: `(${readPageInPage.toString()})(${includeLinks === true}, (${pageDomInPage.toString()})())`,
      returnByValue: true,
    });
    if (res?.exceptionDetails) throw new Error(res.exceptionDetails.text || "could not read the page");
    return res.result.value || {};
  };
  let page = await take();
  // No text on a page Chrome is not drawing: ask once more for it to be
  // shown and read again (#63).
  if (!page.text && page.shown === false && await redraw(tabId)) page = await take();
  // Text in frames (a support chat, an embedded form) follows the page's,
  // each under a line naming its frame.
  const { sections, unread } = await frameTexts(tabId, includeLinks, access);
  for (const section of sections) {
    const heading = `[frame "${section.name}"]`;
    page.text = page.text ? `${page.text}\n\n${heading}\n${section.text}` : `${heading}\n${section.text}`;
    if (includeLinks === true) {
      const seen = new Set((page.links || []).map((link) => link.href));
      for (const link of section.links) {
        if ((page.links || []).length >= 150) break;
        if (seen.has(link.href)) continue;
        seen.add(link.href);
        (page.links ||= []).push(link);
      }
    }
  }
  let note;
  if (!page.text) {
    if (page.shown === false) note = NOT_DRAWN_NOTE;
    else if (page.unshown) {
      note = `the page holds about ${page.unshown} characters of text, but none of it is shown (hidden by CSS). ` +
        "It may still be loading or behind a closed panel: wait_for_selector on what you expect, then read again";
    }
  }
  let text = page.text || "";
  let matches;
  if (typeof query === "string" && query.trim()) {
    ({ text, matches } = focusText(text, query));
  }
  const limit = Math.min(Math.max(Number.isInteger(maxChars) ? maxChars : READ_DEFAULT_CHARS, 1), READ_MAX_CHARS);
  const start = Math.min(Math.max(Number.isInteger(offset) ? offset : 0, 0), text.length);
  const end = Math.min(start + limit, text.length);
  return {
    title: page.title,
    url: page.url,
    text: text.slice(start, end),
    offset: start,
    end,
    total: text.length,
    ...(matches === undefined ? {} : { matches }),
    ...(includeLinks === true ? { links: page.links || [] } : {}),
    ...(note ? { note } : {}),
    ...(sections.length ? { framesRead: sections.length } : {}),
    ...(unread ? { frames: unread } : {}),
  };
}

// Site rules. The server reads the user's policy file and passes its `sites`
// rules with every call; this side enforces them because only the extension
// knows which page a tab is on at the moment of the action.

/** Most specific matching rule for a URL: "allow", "ask" or "block". */
function siteRule(rules, url) {
  if (!Array.isArray(rules) || rules.length === 0) return "allow";
  let host;
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return "allow";
    // "bank.example." is the same site as "bank.example"; a trailing dot must
    // not take a host out from under its rule.
    host = parsed.hostname.toLowerCase().replace(/\.+$/, "");
  } catch {
    return "allow";
  }
  let best = null;
  for (const entry of rules) {
    if (!entry || typeof entry.pattern !== "string") continue;
    const pattern = entry.pattern.trim().toLowerCase().replace(/^\*\./, "").replace(/\.+$/, "");
    const matches = pattern === "*" || host === pattern || host.endsWith("." + pattern);
    if (!matches) continue;
    const specificity = pattern === "*" ? 0 : pattern.length;
    if (!best || specificity > best.specificity) best = { rule: entry.rule, specificity };
  }
  return best && ["allow", "ask", "block"].includes(best.rule) ? best.rule : "allow";
}

function originOf(url) {
  try {
    return new URL(url).origin;
  } catch {
    return String(url);
  }
}

/** clientId → origins the user approved for that task, for "ask" rules. */
const approvedOrigins = new Map();

async function checkSite(clientId, url, rules, action) {
  const rule = siteRule(rules, url);
  if (rule === "allow") return;
  const origin = originOf(url);
  if (rule === "block") {
    throw new Error(`${origin} is blocked by the user's Computer Use policy — do not try to reach it another way`);
  }
  if (approvedOrigins.get(clientId)?.has(origin)) return;
  const answer = await askUser({ kind: "approve", origin, action }, PROMPT_TIMEOUT_MS, clientId);
  if (answer.approved !== true) {
    throw new Error(
      answer.timedOut
        ? `the user did not answer the request to use ${origin}; ask them in the conversation before retrying`
        : `the user declined to let the agent use ${origin}`,
    );
  }
  if (!approvedOrigins.has(clientId)) approvedOrigins.set(clientId, new Set());
  approvedOrigins.get(clientId).add(origin);
}

/**
 * Whether the user's site rules let the agent into a frame on a page it may
 * use: the frame's site is allowed, or it is under an "ask" rule this task was
 * already approved for. A frame never puts a prompt in front of the user; one
 * that would need it is left out, and a blocked one always is.
 */
function frameAllowed(access, url) {
  const rule = siteRule(access?.sites, url);
  if (rule === "allow") return true;
  return rule === "ask" && approvedOrigins.get(access?.clientId)?.has(originOf(url)) === true;
}

/** Check the page a tab is showing right now, for commands that act on a tab. */
async function checkTab(clientId, tabId, rules, action) {
  if (!Array.isArray(rules) || rules.length === 0) return;
  const tab = await chrome.tabs.get(tabId);
  await checkSite(clientId, tab.pendingUrl || tab.url || "", rules, action);
}

// Prompts the user answers in a small extension window: approving a site under
// an "ask" rule, and typing credentials the model must never see. The window
// shows the origin Chrome reports for the tab, not anything the model wrote.

const PROMPT_PAGE = "prompt.html";
const PROMPT_TIMEOUT_MS = 120000;
/** promptId → { spec, resolve, windowId, timer } */
const prompts = new Map();
let nextPromptId = 1;

function finishPrompt(id, answer) {
  const entry = prompts.get(id);
  if (!entry) return;
  prompts.delete(id);
  clearTimeout(entry.timer);
  clearInterval(entry.watcher);
  if (entry.windowId !== null) chrome.windows?.remove(entry.windowId).catch(() => {});
  entry.resolve(answer);
}

/** How often an open prompt checks whether the page has made it moot. */
const PROMPT_WATCH_MS = 1000;

/**
 * Show a prompt and wait for the user. `watch`, when given, runs about once a
 * second while the prompt is open; an answer it returns closes the window and
 * settles the prompt, so a prompt the user has made moot some other way (they
 * typed into the page itself, or the page moved on) does not hang on screen
 * and hold the task until it times out.
 */
async function askUser(spec, timeoutMs = PROMPT_TIMEOUT_MS, clientId = undefined, watch = undefined) {
  const id = String(nextPromptId++);
  // While the user has the prompt, the task's queue is held on purpose; mark
  // the running command so a call queued behind it can say so (#103).
  const holder = clientId === undefined ? undefined : running.get(clientId);
  if (holder) holder.promptSince = Date.now();
  const answer = new Promise((resolve) => {
    prompts.set(id, { spec, resolve, windowId: null, timer: null });
  });
  const entry = prompts.get(id);
  entry.timer = setTimeout(() => finishPrompt(id, { timedOut: true }), timeoutMs);
  if (typeof watch === "function") {
    let busy = false;
    entry.watcher = setInterval(async () => {
      if (busy || !prompts.has(id)) return;
      busy = true;
      try {
        const settled = await watch();
        if (settled) finishPrompt(id, settled);
      } catch {
        // A failed check is not an answer; the next tick tries again.
      } finally {
        busy = false;
      }
    }, PROMPT_WATCH_MS);
  }
  try {
    // A first guess; the page grows its window to fit once it has rendered.
    const height = spec.kind === "credentials" ? 330 + 64 * (spec.fields?.length ?? 1) : 300;
    const win = await chrome.windows.create({
      url: chrome.runtime.getURL(`${PROMPT_PAGE}#${id}`),
      type: "popup",
      width: 440,
      height: Math.min(height, 720),
      focused: true,
    });
    if (prompts.has(id)) entry.windowId = win?.id ?? null;
    else if (win?.id !== undefined) chrome.windows.remove(win.id).catch(() => {});
  } catch (error) {
    finishPrompt(id, { failed: String(error?.message ?? error) });
  }
  return holder ? answer.finally(() => { delete holder.promptSince; }) : answer;
}

chrome.windows?.onRemoved?.addListener((windowId) => {
  for (const [id, entry] of prompts) {
    if (entry.windowId === windowId) finishPrompt(id, { cancelled: true });
  }
});

// Only the extension's own prompt page may read or answer a prompt. A content
// script runs inside a web page, and its sender.url is that page.
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg.type !== "string" || !msg.type.startsWith("cu-prompt-")) return;
  if (!String(sender?.url ?? "").startsWith(chrome.runtime.getURL(PROMPT_PAGE))) return;
  const entry = prompts.get(String(msg.id));
  if (msg.type === "cu-prompt-init") {
    sendResponse(entry ? entry.spec : null);
    return;
  }
  if (!entry) return;
  if (msg.type === "cu-prompt-answer") {
    if (entry.spec.kind === "credentials" && msg.approved === true) {
      const values = {};
      for (const field of entry.spec.fields) {
        const value = msg.values?.[field.index];
        if (typeof value === "string") values[field.index] = value;
      }
      finishPrompt(String(msg.id), { approved: true, values });
    } else {
      finishPrompt(String(msg.id), { approved: msg.approved === true, cancelled: msg.approved !== true });
    }
  }
});

/** Describe snapshot elements by index, inside the page, for the credential prompt. */
function describeFieldsInPage(indices, dom) {
  return indices.map((index) => {
    const el = dom.byIndex(index);
    if (!el) return { index, found: false };
    const byId = el.id ? el.getRootNode().querySelector?.(`label[for="${CSS.escape(el.id)}"]`) : null;
    const label = (el.getAttribute("aria-label") || byId?.innerText || el.closest("label")?.innerText ||
      el.getAttribute("placeholder") || el.getAttribute("name") || el.getAttribute("autocomplete") || "")
      .replace(/\s+/g, " ").trim().slice(0, 60);
    const editable = el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.isContentEditable;
    return { index, found: true, editable, type: el.tagName === "INPUT" ? el.type : el.tagName.toLowerCase(), label };
  });
}

/**
 * Put values into snapshot elements the way typing would, so frameworks that
 * listen for input events (React, Vue) see the change. Runs inside the page.
 */
function fillFieldsInPage(entries, dom) {
  const filled = [];
  const missing = [];
  for (const { index, value } of entries) {
    const el = dom.byIndex(index);
    if (!el) {
      missing.push(index);
      continue;
    }
    el.focus();
    if (el.tagName === "INPUT" || el.tagName === "TEXTAREA") {
      const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), "value")?.set;
      if (setter) setter.call(el, value);
      else el.value = value;
    } else if (el.isContentEditable) {
      el.textContent = value;
    } else {
      missing.push(index);
      continue;
    }
    el.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, inputType: "insertText" }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    filled.push(index);
  }
  return { filled, missing };
}

/**
 * A fingerprint of each snapshot element's current value, inside the page:
 * "" for empty, otherwise its length and a hash, so the worker can tell that a
 * field changed without the value itself ever leaving the page. null when the
 * element is gone.
 */
function fieldMarksInPage(indices, dom) {
  return indices.map((index) => {
    const el = dom.byIndex(index);
    if (!el || !el.isConnected) return null;
    const value = el.tagName === "INPUT" || el.tagName === "TEXTAREA" ? el.value : el.textContent ?? "";
    if (!value) return "";
    let hash = 0x811c9dc5;
    for (let i = 0; i < value.length; i++) hash = Math.imul(hash ^ value.charCodeAt(i), 0x01000193) >>> 0;
    return `${value.length}:${hash.toString(36)}`;
  });
}

async function fieldMarks(tabId, indices) {
  const res = await send(tabId, "Runtime.evaluate", {
    expression: `(${fieldMarksInPage.toString()})(${JSON.stringify(indices)}, (${pageDomInPage.toString()})())`,
    returnByValue: true,
  });
  if (res?.exceptionDetails || !Array.isArray(res?.result?.value)) throw new Error("could not read the fields");
  return res.result.value;
}

const withoutHash = (url) => String(url || "").split("#")[0];

/**
 * Whether an open sign-in prompt has become moot without the user answering
 * it: they typed into the page's own fields instead (or a password manager
 * did), the page moved on (signed in, or went somewhere else), or the tab is
 * gone. Each field must hold a value and at least one must differ from when
 * the prompt opened, so a field the site prefilled does not count as the
 * user's answer.
 */
function credentialWatch(tabId, indices, baseline, startUrl) {
  return async () => {
    let tab;
    try {
      tab = await chrome.tabs.get(tabId);
    } catch {
      return { moot: "tab-closed" };
    }
    if (withoutHash(tab.url) !== withoutHash(startUrl)) return { moot: "navigated" };
    const marks = await fieldMarks(tabId, indices);
    if (marks.every((mark) => mark === null)) return { moot: "fields-gone" };
    const filled = marks.every((mark) => typeof mark === "string" && mark !== "");
    if (filled && marks.some((mark, i) => mark !== baseline[i])) return { moot: "filled-on-page" };
    return null;
  };
}

/** Fill sign-in fields with values the model never sees, and report which landed. */
async function fillCredentialFields(tabId, origin, entries) {
  const res = await send(tabId, "Runtime.evaluate", {
    expression: `(${fillFieldsInPage.toString()})(${JSON.stringify(entries)}, (${pageDomInPage.toString()})())`,
    returnByValue: true,
    userGesture: true,
  });
  if (res?.exceptionDetails) throw new Error("could not fill the fields");
  await markTab(tabId);
  const outcome = res.result.value || { filled: [], missing: [] };
  return { origin, filled: outcome.filled, missing: outcome.missing };
}

const CREDENTIAL_KINDS = ["username", "email", "password", "code", "text"];
const CREDENTIAL_TIMEOUT_MS = 180000;
const CREDENTIAL_MAX_TIMEOUT_MS = 600000;

async function requestCredentials(clientId, p) {
  const fields = Array.isArray(p.fields) ? p.fields : [];
  if (fields.length === 0 || fields.length > 6) {
    throw new Error("fields must list 1 to 6 inputs by their browser_snapshot index");
  }
  const indices = fields.map((field) => field?.index);
  if (!indices.every((index) => Number.isInteger(index) && index >= 0)) {
    throw new Error("each field needs an index from browser_snapshot");
  }
  if (new Set(indices).size !== indices.length) throw new Error("each field index may appear once");
  // The prompt names the tab's site, and the user decides on that. A field in
  // an embedded frame can belong to another site, so it is never filled here.
  const framed = indices.filter((index) => frameForIndex(p.tabId, index));
  if (framed.length) {
    throw new Error(
      `element ${framed.join(", ")} is inside an embedded frame. browser_request_credentials fills only the ` +
        "page's own fields, because its prompt names the page's site and a frame can be another site's; " +
        "ask the user to sign in in that frame themselves",
    );
  }
  const tab = await chrome.tabs.get(p.tabId);
  const url = tab.url || "";
  const described = await send(p.tabId, "Runtime.evaluate", {
    expression: `(${describeFieldsInPage.toString()})(${JSON.stringify(indices)}, (${pageDomInPage.toString()})())`,
    returnByValue: true,
  });
  if (described?.exceptionDetails) throw new Error("could not inspect the page's fields");
  const info = described.result.value || [];
  const lost = info.filter((field) => !field.found).map((field) => field.index);
  if (lost.length) throw new Error(`element ${lost.join(", ")} is no longer on the page — call browser_snapshot again`);
  const readOnly = info.filter((field) => !field.editable).map((field) => field.index);
  if (readOnly.length) throw new Error(`element ${readOnly.join(", ")} is not a text field`);
  const spec = {
    kind: "credentials",
    origin: originOf(url),
    secure: url.startsWith("https:") || /^http:\/\/(localhost|127\.0\.0\.1)(:|\/)/.test(url),
    reason: typeof p.reason === "string" ? p.reason.slice(0, 300) : "",
    fields: fields.map((field, position) => {
      const page = info[position];
      const kind = CREDENTIAL_KINDS.includes(field.kind)
        ? field.kind
        : page.type === "password" ? "password" : page.type === "email" ? "email" : "text";
      return { index: field.index, kind, label: page.label };
    }),
  };
  // The host app already asked the user in its own private prompt (MT Code's
  // in-thread secret card, say) and the server read the answers from the files
  // it wrote. Asking again in Chrome would show the user a second prompt.
  const given = fields.filter((field) => typeof field.value === "string");
  if (given.length) {
    if (given.length !== fields.length) {
      throw new Error("give value_file on every field or on none; the rest would need Chrome's prompt as well");
    }
    const entries = fields.map((field) => ({ index: field.index, value: field.value }));
    return { ...(await fillCredentialFields(p.tabId, spec.origin, entries)), fromHost: true };
  }
  const timeout = Math.min(
    Math.max(Number.isFinite(p.timeoutMs) ? p.timeoutMs : CREDENTIAL_TIMEOUT_MS, 10000),
    CREDENTIAL_MAX_TIMEOUT_MS,
  );
  // If the user types into the page instead of the prompt, or the page moves
  // on, the prompt closes itself rather than waiting out the timeout.
  let watch;
  try {
    watch = credentialWatch(p.tabId, indices, await fieldMarks(p.tabId, indices), url);
  } catch {
    watch = undefined;
  }
  const answer = await askUser(spec, timeout, clientId, watch);
  if (typeof answer.moot === "string") return { origin: spec.origin, moot: answer.moot };
  if (answer.approved !== true) {
    return {
      origin: spec.origin,
      cancelled: answer.cancelled === true,
      timedOut: answer.timedOut === true,
      failed: answer.failed,
    };
  }
  // The page may have navigated while the user typed. Never fill a different site.
  const now = await chrome.tabs.get(p.tabId);
  if (originOf(now.url || "") !== spec.origin) {
    throw new Error(`the tab left ${spec.origin} while the user was typing; nothing was filled`);
  }
  const entries = spec.fields
    .filter((field) => typeof answer.values[field.index] === "string")
    .map((field) => ({ index: field.index, value: answer.values[field.index] }));
  return fillCredentialFields(p.tabId, spec.origin, entries);
}

// ── scroll, drag, console, network, evaluate, text waits ────────────────────

/** Whether a call asked for a readiness condition (selector or text). */
function hasWait(p) {
  return p.waitForSelector !== undefined || p.waitForText !== undefined || p.waitForTextGone !== undefined;
}

/**
 * Whether `needle` is in the rendered text of the page, run inside the page.
 * innerText only holds what is rendered (hidden elements and input values are
 * not part of it), and open shadow roots are added, so web components count.
 */
function visibleTextInPage(needle, dom) {
  const norm = (text) => String(text || "").replace(/\s+/g, " ").toLowerCase();
  const want = norm(needle).trim();
  let text = document.body ? document.body.innerText : "";
  for (const host of dom.queryAll(document, "*")) {
    if (!host.shadowRoot) continue;
    for (const child of host.shadowRoot.children) text += "\n" + (child.innerText || "");
  }
  return { found: norm(text).includes(want), shown: document.visibilityState === "visible" };
}

const TEXT_PROBE_JS = (text) =>
  `(${visibleTextInPage.toString()})(${JSON.stringify(text)}, (${pageDomInPage.toString()})())`;

/** Poll for text to show or to go, in the page and its frames. */
async function waitForTextReadiness(p) {
  const gone = p.waitForText === undefined;
  const text = gone ? p.waitForTextGone : p.waitForText;
  const start = Date.now();
  const deadline = start + (p.waitTimeoutMs ?? 8000);
  const outcome = (status, extra = {}) => ({
    status, condition: gone ? "text_gone" : "visible_text", text, elapsedMs: Date.now() - start, ...extra,
  });
  let redrawn = false;
  while (true) {
    await checkTab(requireClientId(p), p.tabId, p.sites, "read");
    let value;
    try {
      const res = await send(p.tabId, "Runtime.evaluate", { expression: TEXT_PROBE_JS(text), returnByValue: true });
      if (res?.exceptionDetails) return outcome("error", { error: res.exceptionDetails.text || "evaluate failed" });
      value = res?.result?.value ?? {};
    } catch (error) {
      if (error?.dialog) {
        return outcome("error", { error: `the page is paused behind JavaScript ${error.dialog.type} dialog ${error.dialog.id}` });
      }
      if (Date.now() >= deadline) return outcome("error", { error: error.message || "evaluate failed" });
      await sleep(Math.min(100, deadline - Date.now()));
      continue;
    }
    if (!gone && value.found) return outcome("met");
    let frames = { met: false, unread: 0 };
    if (!(gone && value.found)) {
      try {
        frames = await probeFrames(p, TEXT_PROBE_JS(text), "found");
      } catch (error) {
        if (error?.dialog) {
          return outcome("error", { error: `the page is paused behind JavaScript ${error.dialog.type} dialog ${error.dialog.id}` });
        }
      }
    }
    if (!gone && frames.met) return outcome("met", { frame: frames.frame });
    if (gone && !value.found && !frames.met) {
      return outcome("met", frames.unread ? { frames: frames.unread } : {});
    }
    if (value.shown === false && !redrawn && Date.now() < deadline) {
      redrawn = true;
      await redraw(p.tabId);
      continue;
    }
    if (Date.now() >= deadline) {
      return outcome("timeout", {
        ...(frames.unread ? { frames: frames.unread } : {}),
        ...(value.shown === false ? { note: NOT_DRAWN_NOTE } : {}),
      });
    }
    await sleep(Math.min(150, deadline - Date.now()));
  }
}

/// Most elements a search looks through.
const SEARCH_ELEMENTS = 4000;
/// How long one pass of a search may name elements, well inside
/// EVALUATE_TIMEOUT_MS: a slow page is finished in another pass instead.
const SEARCH_BUDGET_MS = 1500;

/**
 * browser_snapshot with query: the whole snapshot, filtered, indices unchanged.
 * One pass over the page unless it is too slow for that; each pass names at
 * least 250 elements, or all that are left.
 */
async function snapshotQuery(tabId, p) {
  if (typeof p.query !== "string" || !p.query.trim() || p.query.length > 200) {
    throw new Error("query must be nonempty text of at most 200 characters");
  }
  const want = p.query.trim().toLowerCase();
  const limit = p.limit ?? 250;
  if (!Number.isSafeInteger(limit) || limit < 1 || limit > 250) throw new Error("limit must be an integer from 1 to 250");
  const matches = [];
  let first;
  let offset = 0;
  while (offset < SEARCH_ELEMENTS) {
    const page = await snapshot(tabId, { offset, limit: SEARCH_ELEMENTS - offset, access: p, search: true });
    first ??= page;
    const elements = page.elements ?? [];
    for (const element of elements) {
      const text = `${element.tag ?? ""} ${element.label ?? ""} ${element.state ?? ""}`.toLowerCase();
      if (text.includes(want)) matches.push(element);
    }
    offset += elements.length;
    if (!elements.length || offset >= (page.total ?? 0)) break;
  }
  const kept = matches.slice(0, limit);
  const note = `${matches.length} of ${offset} elements match "${p.query.trim()}"` +
    (matches.length > kept.length ? `; the first ${kept.length} are listed` : "") +
    (offset < (first?.total ?? 0) ? `; only the first ${offset} of ${first.total} elements were searched` : "");
  return {
    ...first, elements: kept, offset: 0, limit, total: kept.length, truncated: false,
    query: p.query.trim(), note: first?.note ? `${first.note}; ${note}` : note,
  };
}

const SCROLL_DIRECTIONS = { up: [0, -1], down: [0, 1], left: [-1, 0], right: [1, 0] };

/** An indexed element's centre after scrolling it into view, in its own document. */
const ELEMENT_CENTRE_JS = (index) => `(() => {
  const dom = (${pageDomInPage.toString()})();
  const el = dom.byIndex(${index});
  if (!el) return { ok: false, reason: 'element ${index} is no longer on the page' };
  el.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  const label = String(el.getAttribute('aria-label') || el.innerText || el.getAttribute('title') || '')
    .replace(/\\s+/g, ' ').trim().slice(0, 50);
  return { ok: true, x: r.left + r.width / 2, y: r.top + r.height / 2, tag: el.tagName.toLowerCase(), label,
    rect: { left: r.left, top: r.top, width: r.width, height: r.height } };
})()`;

/**
 * The scroll position of whatever scrolls at a viewport point (the nearest
 * scrollable ancestor of the element there, else the page). With `to`, jump
 * that container to its top or bottom first.
 */
const SCROLL_STATE_JS = (x, y, to, horizontal) => `(() => {
  const at = document.elementFromPoint(${x}, ${y});
  const page = document.scrollingElement || document.documentElement;
  const scrolls = (el) => {
    if (!(el instanceof Element) || el === document.body || el === document.documentElement) return false;
    const style = getComputedStyle(el);
    const overflow = ${horizontal ? "style.overflowX" : "style.overflowY"};
    return /(auto|scroll|overlay)/.test(overflow) &&
      (${horizontal ? "el.scrollWidth > el.clientWidth + 1" : "el.scrollHeight > el.clientHeight + 1"});
  };
  let box = at;
  while (box && !scrolls(box)) box = box.parentElement || (box.getRootNode() instanceof ShadowRoot ? box.getRootNode().host : null);
  const el = box || page;
  const to = ${JSON.stringify(to ?? null)};
  if (to === 'top') ${horizontal ? "el.scrollLeft = 0" : "el.scrollTop = 0"};
  if (to === 'bottom') ${horizontal ? "el.scrollLeft = el.scrollWidth" : "el.scrollTop = el.scrollHeight"};
  const name = el === page ? 'the page' : el.tagName.toLowerCase() +
    (el.getAttribute('aria-label') ? ' "' + el.getAttribute('aria-label').slice(0, 40) + '"' : el.id ? '#' + el.id : '');
  return {
    target: name,
    top: Math.round(el.scrollTop), left: Math.round(el.scrollLeft),
    height: Math.round(el.scrollHeight), width: Math.round(el.scrollWidth),
    viewHeight: Math.round(el === page ? innerHeight : el.clientHeight),
    viewWidth: Math.round(el === page ? innerWidth : el.clientWidth),
  };
})()`;

function scrollLine(direction, state) {
  const vertical = direction === "up" || direction === "down";
  const pos = vertical ? state.top : state.left;
  const size = vertical ? state.height : state.width;
  const view = vertical ? state.viewHeight : state.viewWidth;
  const end = pos + view >= size - 2;
  const start = pos <= 1;
  const edge = vertical ? (end ? "; it is at the bottom" : start ? "; it is at the top" : "")
    : (end ? "; it is at the right edge" : start ? "; it is at the left edge" : "");
  return `${state.target} is at ${pos} of ${size} px (${view} px in view)${edge}`;
}

/** Where a scroll or drag acts: an index, a viewport point, or the page's centre. */
async function pointFor(tabId, p, { index, x, y }, what) {
  if (index !== undefined) {
    if (!Number.isInteger(index) || index < 0) throw new Error(`${what} index must be an element index from browser_snapshot`);
    const frame = await liveFrameForIndex(tabId, index, p);
    const found = await evaluateValue(tabId, ELEMENT_CENTRE_JS(index), `${what} failed`, frame);
    if (!found.ok) throw new Error(found.reason);
    const point = await pointInPage(tabId, frame, found.x, found.y);
    if (point.why) throw new Error(`${describeTarget(index, found)} cannot be reached — ${point.why}`);
    return { x: point.x, y: point.y, local: { x: found.x, y: found.y }, frame, label: describeTarget(index, found) };
  }
  if (x !== undefined || y !== undefined) {
    if (!Number.isFinite(x) || !Number.isFinite(y)) throw new Error(`${what} needs both x and y (viewport CSS pixels)`);
    return { x, y, local: { x, y }, label: `(${Math.round(x)}, ${Math.round(y)})` };
  }
  const view = await evaluateValue(tabId, "({ w: innerWidth, h: innerHeight })", `${what} failed`);
  return { x: view.w / 2, y: view.h / 2, local: { x: view.w / 2, y: view.h / 2 }, label: null };
}

/** browser_scroll: wheel input at a point, or a jump to the top or bottom. */
async function scrollTab(tabId, p) {
  const direction = p.direction ?? (p.to === "top" ? "up" : "down");
  if (!SCROLL_DIRECTIONS[direction]) throw new Error("direction must be up, down, left or right");
  const amount = p.amount ?? 5;
  if (!Number.isInteger(amount) || amount < 1 || amount > 50) throw new Error("amount must be an integer from 1 to 50");
  if (p.to !== undefined && p.to !== "top" && p.to !== "bottom") throw new Error("to must be top or bottom");
  const at = await pointFor(tabId, p, p, "scroll");
  const horizontal = direction === "left" || direction === "right";
  await paintCursor(tabId, at.x, at.y).catch(() => {});
  let state;
  let jumped = null;
  if (p.to !== undefined) {
    state = jumped = await evaluateValue(tabId, SCROLL_STATE_JS(at.local.x, at.local.y, p.to, horizontal), "scroll failed", at.frame);
    await sleep(150);
  } else {
    const [dx, dy] = SCROLL_DIRECTIONS[direction];
    await send(tabId, "Input.dispatchMouseEvent", { type: "mouseMoved", x: at.x, y: at.y, button: "none", buttons: 0, pointerType: "mouse" });
    for (let step = 0; step < amount; step++) {
      await send(tabId, "Input.dispatchMouseEvent", {
        type: "mouseWheel", x: at.x, y: at.y, deltaX: dx * 100, deltaY: dy * 100, pointerType: "mouse",
      });
      await sleep(16);
    }
    await sleep(150);
  }
  // Measured at the same point, in its own document's coordinates.
  state = await evaluateValue(tabId, SCROLL_STATE_JS(at.local.x, at.local.y, null, horizontal), "scroll failed", at.frame).catch(() => state);
  await markTab(tabId);
  const line = scrollLine(direction, state ?? { target: "the page", top: 0, left: 0, height: 0, width: 0, viewHeight: 0, viewWidth: 0 });
  const what = p.to !== undefined ? `scrolled to the ${p.to}` : `scrolled ${direction} ${amount}`;
  // An endless list loads more once the bottom is reached, so it is not at the
  // bottom any more by the time it is measured: say that it grew.
  const size = (s) => (horizontal ? s?.width : s?.height) ?? 0;
  const grew = jumped && size(state) > size(jumped) + 2 ? `; it then grew from ${size(jumped)} to ${size(state)} px (it loads more as it is scrolled)` : "";
  return { text: `${what} in tab ${tabId}${at.label ? ` at ${at.label}` : ""}: ${line}${grew}`, position: state };
}

/** tabId → resolver for the next Input.dragIntercepted (see dragInTab). */
const dragWaiters = new Map();

/**
 * browser_drag: press, move in steps, release. With drag interception on,
 * Chrome hands an HTML drag and drop to us instead of running it natively
 * (which needs a real OS drag session a background tab never gets), and it is
 * finished with Input.dispatchDragEvent at the target.
 */
async function dragInTab(tabId, p) {
  const steps = p.steps ?? 12;
  if (!Number.isInteger(steps) || steps < 1 || steps > 50) throw new Error("steps must be an integer from 1 to 50");
  const from = await pointFor(tabId, p, { index: p.fromIndex, x: p.fromX, y: p.fromY }, "drag start");
  if (p.fromIndex === undefined && p.fromX === undefined) throw new Error("give from_index, or from_x and from_y");
  if (p.toIndex === undefined && p.toX === undefined) throw new Error("give to_index, or to_x and to_y");
  const to = await pointFor(tabId, p, { index: p.toIndex, x: p.toX, y: p.toY }, "drop target");
  let intercepted = null;
  const caught = new Promise((resolve) => dragWaiters.set(tabId, resolve));
  caught.then((data) => { intercepted = data; });
  const intercepting = await send(tabId, "Input.setInterceptDrags", { enabled: true }).then(() => true, () => false);
  let route = "mouse";
  try {
    await paintCursor(tabId, from.x, from.y).catch(() => {});
    await send(tabId, "Input.dispatchMouseEvent", { type: "mouseMoved", x: from.x, y: from.y, button: "none", buttons: 0, pointerType: "mouse" });
    await send(tabId, "Input.dispatchMouseEvent", {
      type: "mousePressed", x: from.x, y: from.y, button: "left", buttons: 1, clickCount: 1, pointerType: "mouse",
    });
    for (let step = 1; step <= steps; step++) {
      const t = step / steps;
      const at = { x: from.x + (to.x - from.x) * t, y: from.y + (to.y - from.y) * t };
      await send(tabId, "Input.dispatchMouseEvent", { type: "mouseMoved", x: at.x, y: at.y, button: "left", buttons: 1, pointerType: "mouse" });
      await sleep(16);
      if (intercepted) break;
    }
    await sleep(30);
    if (intercepted) {
      route = "drag and drop";
      for (const type of ["dragEnter", "dragOver", "drop"]) {
        await send(tabId, "Input.dispatchDragEvent", { type, x: to.x, y: to.y, data: intercepted });
      }
    }
    await send(tabId, "Input.dispatchMouseEvent", {
      type: "mouseReleased", x: to.x, y: to.y, button: "left", buttons: 0, clickCount: 1, pointerType: "mouse",
    });
  } finally {
    dragWaiters.delete(tabId);
    if (intercepting) await send(tabId, "Input.setInterceptDrags", { enabled: false }).catch(() => {});
  }
  await paintCursor(tabId, to.x, to.y).catch(() => {});
  await markTab(tabId);
  const name = (end) => end.label ?? `(${Math.round(end.x)}, ${Math.round(end.y)})`;
  return { text: `dragged ${name(from)} to ${name(to)} in tab ${tabId} (${route}, ${steps} steps)`, route };
}

// Console: every level, from the same replay browser_page_errors takes (Runtime
// on, replay, Runtime off), plus the logged errors captured since attach.
const CONSOLE_KEEP = 1000;
const CONSOLE_LEVELS = { log: "log", debug: "debug", info: "info", error: "error", warning: "warning", warn: "warning",
  assert: "error", trace: "log", dir: "log", dirxml: "log", table: "log", clear: "log", count: "log",
  timeEnd: "log", startGroup: "log", startGroupCollapsed: "log", endGroup: "log", profile: "debug", profileEnd: "debug" };

function consoleEntry(method, params) {
  if (method === "Runtime.consoleAPICalled") {
    const level = CONSOLE_LEVELS[params?.type] ?? "log";
    const parts = (params.args ?? []).map((arg) =>
      arg.value !== undefined ? (typeof arg.value === "object" ? JSON.stringify(arg.value) : String(arg.value))
        : String(arg.description ?? arg.unserializableValue ?? arg.type ?? "").split("\n")[0]);
    const frame = params.stackTrace?.callFrames?.[0];
    return { level, at: params.timestamp, text: redactText(parts.join(" ") || (params.type === "assert" ? "Assertion failed" : "")),
      url: scriptPlace(frame?.url, frame?.lineNumber, frame?.columnNumber) };
  }
  if (method === "Runtime.exceptionThrown") {
    const problem = pageProblem(method, params);
    return problem ? { level: "error", at: problem.at, text: problem.text, url: problem.url } : null;
  }
  return null;
}

async function consoleMessages(tabId, p) {
  const levels = p.levels ?? ["error", "warning", "info", "log", "debug"];
  if (!Array.isArray(levels) || !levels.length || levels.some((l) => !["error", "warning", "info", "log", "debug"].includes(l))) {
    throw new Error("levels must be a list of error, warning, info, log and debug");
  }
  const limit = p.limit ?? 50;
  if (!Number.isInteger(limit) || limit < 1 || limit > 200) throw new Error("limit must be an integer from 1 to 200");
  if (p.pattern !== undefined && (typeof p.pattern !== "string" || p.pattern.length > 200)) throw new Error("pattern must be text of at most 200 characters");
  const fresh = !attached.has(tabId);
  if (fresh) await withDeadline(attach(tabId), "attaching to the tab");
  if (dialogs.has(tabId)) throw new Error(`the console cannot be read while the page waits on JavaScript dialog ${dialogs.get(tabId).id}`);
  const replay = { since: -Infinity, entries: [], dropped: 0, console: true };
  replays.set(tabId, replay);
  let failed;
  try {
    await withDeadline(chrome.debugger.sendCommand({ tabId }, "Runtime.enable"), "Runtime.enable", WATCH_TIMEOUT_MS);
    await sleep(REPLAY_SETTLE_MS);
  } catch {
    failed = "Chrome did not hand over the page's console (the page did not answer)";
  } finally {
    if (replays.get(tabId) === replay) replays.delete(tabId);
    await withDeadline(chrome.debugger.sendCommand({ tabId }, "Runtime.disable"), "Runtime.disable", WATCH_TIMEOUT_MS).catch(() => {});
  }
  const logged = (captures.get(tabId)?.entries ?? []).map((e) => ({ level: "error", at: e.at, text: e.text, url: e.url, repeats: e.repeats }));
  const want = p.pattern?.trim().toLowerCase();
  const all = [...replay.entries, ...logged].sort((a, b) => a.at - b.at)
    .filter((e) => levels.includes(e.level) && (!want || `${e.text} ${e.url ?? ""}`.toLowerCase().includes(want)));
  const kept = all.slice(-limit);
  const now = Date.now();
  const lines = kept.map((e) => `[${e.level} ${agoText(now - e.at)} ago] ${e.text}${e.url ? `  (${e.url})` : ""}${e.repeats ? ` ×${e.repeats}` : ""}`);
  const head = `console of tab ${tabId}: ${kept.length} message${kept.length === 1 ? "" : "s"}` +
    (all.length > kept.length ? ` (the newest of ${all.length})` : "") +
    (want ? ` containing "${p.pattern.trim()}"` : "") + ", oldest first";
  return {
    text: [head + (failed ? ` — ${failed}` : "") + (fresh ? " — the agent attached just now; earlier messages are what Chrome kept" : ""),
      ...(lines.length ? lines : ["(none)"])].join("\n"),
    count: kept.length,
  };
}

// Network: the requests a tab made. Chrome's resource timing lists what the
// current document loaded since it started, without the Network domain (which
// would stream every request's headers to the extension). The first
// browser_network call on a tab also turns the Network domain on for as long as
// the agent stays attached, so later requests are kept with their status and
// their bodies can be read. Headers, cookies and query strings never leave here.
/** tabId → { since, byId: Map(id → entry), order: [ids] } */
const netCaptures = new Map();
const NET_KEEP = 500;
const NET_TYPES = new Set(["document", "script", "xhr", "fetch", "stylesheet", "image", "font", "media", "websocket"]);
const netType = (type) => {
  const t = String(type || "").toLowerCase();
  return NET_TYPES.has(t) ? t : "other";
};
const PERF_TYPES = { navigation: "document", xmlhttprequest: "xhr", fetch: "fetch", script: "script", css: "stylesheet",
  link: "stylesheet", img: "image", image: "image", video: "media", audio: "media", font: "font", iframe: "document" };

function recordNetwork(tabId, method, params) {
  const cap = netCaptures.get(tabId);
  if (!cap || !params?.requestId) return;
  const id = `n${params.requestId}`;
  let entry = cap.byId.get(id);
  if (method === "Network.requestWillBeSent") {
    if (entry && params.redirectResponse) entry.status = params.redirectResponse.status;
    const hadQuery = /\?/.test(params.request?.url ?? "");
    entry = { id, requestId: params.requestId, method: params.request?.method ?? "GET",
      url: redactUrl(params.request?.url) + (hadQuery ? "?…" : ""), type: netType(params.type),
      at: Math.round((params.wallTime ?? Date.now() / 1000) * 1000), started: params.timestamp };
    if (!cap.byId.has(id)) cap.order.push(id);
    cap.byId.set(id, entry);
    while (cap.order.length > NET_KEEP) cap.byId.delete(cap.order.shift());
    return;
  }
  if (!entry) return;
  if (method === "Network.responseReceived") {
    entry.status = params.response?.status;
    entry.mime = params.response?.mimeType;
    entry.type = netType(params.type ?? entry.type);
  } else if (method === "Network.loadingFinished") {
    entry.size = params.encodedDataLength;
    if (entry.started !== undefined) entry.ms = Math.round((params.timestamp - entry.started) * 1000);
    entry.done = true;
  } else if (method === "Network.loadingFailed") {
    entry.failed = params.canceled ? "canceled" : (params.errorText || "failed");
    if (entry.started !== undefined) entry.ms = Math.round((params.timestamp - entry.started) * 1000);
  }
}

const PERF_ENTRIES_JS = `(() => {
  const out = [];
  for (const e of performance.getEntriesByType('navigation').concat(performance.getEntriesByType('resource'))) {
    out.push({ url: e.name, type: e.initiatorType || e.entryType, at: Math.round(performance.timeOrigin + e.startTime),
      ms: Math.round(e.duration), size: e.transferSize || e.encodedBodySize || 0, status: e.responseStatus || 0 });
  }
  return out.slice(-1000);
})()`;

function sizeText(bytes) {
  if (!Number.isFinite(bytes) || bytes <= 0) return "-";
  return bytes < 1024 ? `${bytes} B` : bytes < 1048576 ? `${(bytes / 1024).toFixed(1)} KB` : `${(bytes / 1048576).toFixed(1)} MB`;
}

async function networkRequests(tabId, p) {
  const limit = p.limit ?? 50;
  if (!Number.isInteger(limit) || limit < 1 || limit > 200) throw new Error("limit must be an integer from 1 to 200");
  const maxChars = p.maxChars ?? 20000;
  if (!Number.isInteger(maxChars) || maxChars < 100 || maxChars > 100000) throw new Error("max_chars must be an integer from 100 to 100000");
  if (p.types !== undefined && (!Array.isArray(p.types) || p.types.some((t) => !NET_TYPES.has(t) && t !== "other"))) {
    throw new Error("types must be a list of document, script, xhr, fetch, stylesheet, image, font, media, websocket and other");
  }
  if (p.filter !== undefined && (typeof p.filter !== "string" || p.filter.length > 500)) throw new Error("filter must be text of at most 500 characters");
  if (!attached.has(tabId)) await withDeadline(attach(tabId), "attaching to the tab");
  let cap = netCaptures.get(tabId);
  let started = false;
  if (!cap) {
    cap = { since: Date.now(), byId: new Map(), order: [] };
    netCaptures.set(tabId, cap);
    await withDeadline(send(tabId, "Network.enable", { maxTotalBufferSize: 20000000, maxResourceBufferSize: 5000000 }),
      "Network.enable", WATCH_TIMEOUT_MS).catch(() => {});
    started = true;
  }
  if (p.requestId !== undefined) return networkDetail(tabId, cap, p, maxChars);
  let perf = [];
  try {
    perf = await evaluateValue(tabId, PERF_ENTRIES_JS, "could not read the page's resource timing");
  } catch {}
  const earlier = (perf ?? []).map((e, i) => ({ id: `r${i}`, method: "-", url: redactUrl(e.url) + (/\?/.test(e.url) ? "?…" : ""),
    type: PERF_TYPES[e.type] ?? "other", at: e.at, ms: e.ms, size: e.size, status: e.status || undefined, earlier: true }))
    .filter((e) => e.at < cap.since);
  const captured = cap.order.map((id) => cap.byId.get(id));
  const want = p.filter?.toLowerCase();
  const rows = [...earlier, ...captured].sort((a, b) => a.at - b.at).filter((e) =>
    (!want || e.url.toLowerCase().includes(want)) &&
    (!p.types || p.types.includes(e.type)) &&
    (!p.failedOnly || e.failed || (e.status ?? 0) >= 400));
  const kept = rows.slice(-limit);
  const now = Date.now();
  const lines = kept.map((e) => [e.id, e.method, e.failed ? `failed: ${e.failed}` : String(e.status ?? (e.earlier ? "?" : "…")), e.type,
    sizeText(e.size), Number.isFinite(e.ms) ? `${e.ms} ms` : "-", `${agoText(now - e.at)} ago`, e.url].join("  "));
  const head = `network of tab ${tabId}: ${kept.length} request${kept.length === 1 ? "" : "s"}` +
    (rows.length > kept.length ? ` (the newest of ${rows.length})` : "") + ", oldest first. " +
    (started ? "Capture with status and bodies starts now (the first browser_network call on this tab); the rows below are from the page's own resource timing, without bodies. Repeat the action or reload, then list again to read bodies."
      : `Ids starting with n were captured since ${agoText(now - cap.since)} ago and their bodies can be read with request_id and include_body; ids starting with r come from the page's resource timing, without bodies.`);
  return { text: [head, ...(lines.length ? lines : ["(none)"])].join("\n"), count: kept.length };
}

async function networkDetail(tabId, cap, p, maxChars) {
  if (typeof p.requestId !== "string" || !p.requestId) throw new Error("request_id must be an id from browser_network's list, such as n1234.5");
  if (p.requestId.startsWith("r")) {
    throw new Error(`${p.requestId} came from the page's resource timing, from before capture started, so its details and body are not available. Repeat the action or reload the page, then list again and use an id starting with n`);
  }
  const entry = cap.byId.get(p.requestId);
  if (!entry) throw new Error(`no captured request ${p.requestId} in tab ${tabId} (the capture keeps the latest ${NET_KEEP}); list again`);
  const lines = [`${entry.method} ${entry.url}`, `type ${entry.type}${entry.mime ? `, ${entry.mime}` : ""}`,
    entry.failed ? `failed: ${entry.failed}` : `status ${entry.status ?? "pending"}`,
    `size ${sizeText(entry.size)}${Number.isFinite(entry.ms) ? `, ${entry.ms} ms` : ""}`];
  if (p.includeBody === true) {
    if (!entry.done) {
      lines.push("body: not available (the request has not finished, or failed)");
    } else {
      try {
        const res = await withDeadline(send(tabId, "Network.getResponseBody", { requestId: entry.requestId }), "Network.getResponseBody", 5000);
        const textual = !res.base64Encoded && /^(text\/|application\/(json|javascript|xml|x-www-form-urlencoded|ld\+json|graphql)|image\/svg)/i.test(entry.mime ?? "text/plain");
        if (!textual) lines.push(`body: ${entry.mime || "binary"} content, not shown`);
        else {
          const body = String(res.body ?? "");
          lines.push(`body (${body.length} characters${body.length > maxChars ? `, the first ${maxChars} shown` : ""}):`, body.slice(0, maxChars));
        }
      } catch (error) {
        lines.push(`body: Chrome no longer holds it (${error?.message || "not available"})`);
      }
    }
  }
  return { text: lines.join("\n") };
}

/** browser_evaluate: an expression in the page, gated by the host's policy check. */
async function evaluateInTab(tabId, p) {
  if (p.evaluateAllowed !== true) {
    throw new Error('browser_evaluate is off. The user can turn it on by setting "evaluate": "allow" in policy.json');
  }
  if (typeof p.expression !== "string" || !p.expression.trim() || p.expression.length > 20000) {
    throw new Error("expression must be nonempty JavaScript of at most 20000 characters");
  }
  const timeout = p.timeoutMs ?? 5000;
  if (!Number.isInteger(timeout) || timeout < 0 || timeout > 10000) throw new Error("timeout_ms must be an integer from 0 to 10000");
  const maxChars = p.maxChars ?? 10000;
  if (!Number.isInteger(maxChars) || maxChars < 100 || maxChars > 100000) throw new Error("max_chars must be an integer from 100 to 100000");
  let frame;
  let prefix = "";
  if (p.index !== undefined) {
    frame = await liveFrameForIndex(tabId, p.index, p);
    prefix = `const el = (${pageDomInPage.toString()})().byIndex(${p.index}); if (!el) throw new Error('element ${p.index} is no longer on the page');\n`;
  }
  // A function body so `el` is in scope and statements are allowed; the last
  // expression is what the caller wrote, returned and awaited.
  const expression = `(async () => { ${prefix}return (${p.expression}\n); })()`;
  // Chrome's own `timeout` stops only code that is running, not a promise that
  // is still pending, so the same limit also bounds the wait for the answer.
  const res = await evaluateIn(tabId, frame, {
    expression, returnByValue: true, awaitPromise: true, userGesture: false,
    ...(timeout > 0 ? { timeout } : {}),
  }, timeout || undefined).catch((error) => {
    if (error?.dialog || !timeout || !/^Runtime\.evaluate (timed out|was stopped)/.test(error?.message ?? "")) throw error;
    throw new Error(`the expression did not finish within ${timeout} ms (timeout_ms). What it did so far is unknown and a pending ` +
      "promise keeps running in the page: look at the page before running it again");
  });
  if (res?.exceptionDetails) {
    const ex = res.exceptionDetails;
    throw new Error(`the expression threw: ${redactText(ex.exception?.description?.split("\n")[0] ?? ex.text ?? "error")}`);
  }
  const value = res?.result?.value;
  const json = value !== undefined ? JSON.stringify(value)
    : res?.result?.type === "undefined" ? "undefined" : String(res?.result?.description ?? "");
  const cut = json.length > maxChars;
  await markTab(tabId);
  return { text: `${res?.result?.type ?? "value"}: ${cut ? json.slice(0, maxChars) + `… (${json.length} characters, cut at ${maxChars})` : json}` };
}

// ── downloads ───────────────────────────────────────────────────────────────
//
// Downloads go to the user's Downloads folder through chrome.downloads, with
// Chrome's own safety checks: a file Chrome flags as dangerous is cancelled,
// never accepted, and nothing is ever opened. The agent's downloads are
// remembered (per client, for this service worker's life) for
// browser_list_downloads.

/** downloadId → { clientId, at } */
const agentDownloads = new Map();
const DOWNLOAD_KEEP = 200;

const DOWNLOAD_TARGET_JS = (index) => `(() => {
  const dom = (${pageDomInPage.toString()})();
  const el = dom.byIndex(${index});
  if (!el) return { ok: false, reason: 'element ${index} is no longer on the page' };
  const link = el.closest('a[href],area[href]');
  const label = String(el.getAttribute('aria-label') || el.innerText || el.getAttribute('title') || '').replace(/\\s+/g, ' ').trim().slice(0, 60);
  return { ok: true, href: link ? link.href : null, name: link ? link.getAttribute('download') : null,
    tag: el.tagName.toLowerCase(), label };
})()`;

function checkFilename(name) {
  if (name === undefined) return undefined;
  if (typeof name !== "string" || !name.trim() || name.length > 200 || /[\\/]/.test(name) || name === "." || name === ".." ||
      /[<>:"|?*\u0000-\u001f]/.test(name)) {
    throw new Error("filename must be a plain file name (no folders or special characters), at most 200 characters");
  }
  return name.trim();
}

const downloadItem = async (id) => (await chrome.downloads.search({ id }))[0];

function describeDownload(item) {
  const name = item.filename ? item.filename.split(/[\\/]/).pop() : "(unnamed)";
  const size = sizeText(item.fileSize > 0 ? item.fileSize : item.totalBytes);
  const state = item.state === "complete" ? "complete"
    : item.state === "interrupted" ? `interrupted (${item.error || "unknown"})`
    : item.danger && !["safe", "accepted"].includes(item.danger) ? `held by Chrome as ${item.danger}`
    : item.totalBytes > 0 ? `in progress, ${Math.round((100 * item.bytesReceived) / item.totalBytes)}%` : "in progress";
  return { name, size, state, path: item.filename || "", source: redactUrl(item.finalUrl || item.url) };
}

/** Wait for a download to end, cancelling it if Chrome calls it dangerous. */
async function settleDownload(id, deadline) {
  while (true) {
    const item = await downloadItem(id);
    if (!item) throw new Error("the download disappeared (it was removed from Chrome's list)");
    if (item.danger && !["safe", "accepted"].includes(item.danger) && item.state !== "complete") {
      await chrome.downloads.cancel(id).catch(() => {});
      return { item, blocked: item.danger };
    }
    if (item.state !== "in_progress" || Date.now() >= deadline) return { item };
    await sleep(250);
  }
}

async function downloadInTab(clientId, p) {
  const timeout = p.timeoutMs ?? 60000;
  if (!Number.isInteger(timeout) || timeout < 1000 || timeout > 300000) throw new Error("timeout_ms must be an integer from 1000 to 300000");
  const filename = checkFilename(p.filename);
  if ((p.index === undefined) === (p.url === undefined)) throw new Error("give index (from browser_snapshot) or url, not both");
  const start = Date.now();
  let id;
  let source;
  if (p.url !== undefined) {
    if (typeof p.url !== "string" || !/^(https?|data):/i.test(p.url)) throw new Error("url must be an http, https or data address");
    await checkSite(clientId, p.url, p.sites, "download from");
    source = p.url;
  } else {
    const frame = await liveFrameForIndex(p.tabId, p.index, p);
    const found = await evaluateValue(p.tabId, DOWNLOAD_TARGET_JS(p.index), "could not read the element", frame);
    if (!found.ok) throw new Error(found.reason);
    if (found.href && /^(https?|data):/i.test(found.href)) {
      await checkSite(clientId, found.href, p.sites, "download from");
      source = found.href;
    } else {
      // A button (or a blob: link) that makes the page start the download:
      // press it and take the download Chrome creates within a few seconds.
      const created = new Promise((resolve) => {
        const timer = setTimeout(() => { chrome.downloads.onCreated.removeListener(seen); resolve(null); }, 10000);
        function seen(item) {
          clearTimeout(timer);
          chrome.downloads.onCreated.removeListener(seen);
          resolve(item);
        }
        chrome.downloads.onCreated.addListener(seen);
      });
      noteAgentInput(clientId, p.tabId);
      await clickElement(p.tabId, p.index, p);
      const item = await created;
      if (!item) throw new Error(`pressing [${p.index}] did not start a download within 10 s; nothing was saved`);
      id = item.id;
      const from = item.finalUrl || item.url;
      if (/^https?:/i.test(from)) {
        try {
          await checkSite(clientId, from, p.sites, "download from");
        } catch (error) {
          await chrome.downloads.cancel(id).catch(() => {});
          await chrome.downloads.erase({ id }).catch(() => {});
          throw error;
        }
      }
    }
  }
  if (id === undefined) {
    id = await chrome.downloads.download({ url: source, conflictAction: "uniquify", saveAs: false, ...(filename ? { filename } : {}) });
  }
  agentDownloads.set(id, { clientId, at: Date.now() });
  while (agentDownloads.size > DOWNLOAD_KEEP) agentDownloads.delete(agentDownloads.keys().next().value);
  const { item, blocked } = await settleDownload(id, start + timeout);
  const d = describeDownload(item);
  if (blocked) {
    throw new Error(`Chrome flagged the download from ${d.source} as ${blocked}, so it was cancelled and not kept. Nothing was opened`);
  }
  if (item.state === "interrupted") throw new Error(`the download from ${d.source} was interrupted (${item.error || "unknown reason"})`);
  if (item.state !== "complete") {
    return { text: `still downloading ${d.name} after ${Math.round(timeout / 1000)} s (${d.state}); browser_list_downloads shows how it ends`, id };
  }
  return { text: `downloaded ${d.name} (${d.size}${item.mime ? `, ${item.mime}` : ""}) to ${d.path} from ${d.source}`, id, path: d.path };
}

async function listDownloads(clientId, p) {
  const limit = p.limit ?? 20;
  if (!Number.isInteger(limit) || limit < 1 || limit > 100) throw new Error("limit must be an integer from 1 to 100");
  const mine = [...agentDownloads.entries()].filter(([, entry]) => entry.clientId === clientId).slice(-limit);
  const now = Date.now();
  const lines = [];
  for (const [id, entry] of mine) {
    const item = await downloadItem(id);
    if (!item) {
      lines.push(`#${id}  removed from Chrome's list`);
      continue;
    }
    const d = describeDownload(item);
    lines.push(`#${id}  ${d.state}  ${d.size}  ${agoText(now - entry.at)} ago  ${d.path || d.name}  from ${d.source}`);
  }
  return { text: [`downloads the agent started: ${lines.length}, oldest first`, ...(lines.length ? lines : ["(none)"])].join("\n") };
}

// ── dispatch ────────────────────────────────────────────────────────────────

/** The calling client's id, once it is checked that it owns the tab and may do `verb` on its site. */
async function requireTab(p, verb) {
  const clientId = requireClientId(p);
  assertOwned(clientId, p.tabId);
  await checkTab(clientId, p.tabId, p.sites, verb);
  return clientId;
}

const handlers = {
  ping: async () => ({ pong: true }),
  open_tab: async (p) => {
    const clientId = requireClientId(p);
    if (p.url) await checkSite(clientId, p.url, p.sites, "open");
    return openTab(clientId, p.url);
  },
  list_tabs: async (p) => listTabs(requireClientId(p), p.all === true),
  use_tab: async (p) => {
    const clientId = requireClientId(p);
    await checkTab(clientId, p.tabId, p.sites, "take over");
    return adoptTab(clientId, p.tabId);
  },
  release_tab: async (p) => releaseTab(requireClientId(p), p.tabId),
  select_tab: async (p) => {
    const clientId = requireClientId(p);
    assertOwned(clientId, p.tabId);
    // The tool contract is "make one of the agent's tabs the visible one. Does
    // not affect the user's tabs" — but activating unconditionally yanked the
    // window away from whatever the user was doing, mid-typing, which is the
    // one thing openTab's `active:false` exists to prevent. Everything the
    // agent needs (insertText, dispatchKeyEvent, Page.captureScreenshot) works
    // on a background tab, so focus only moves when the user is already
    // looking at an agent tab; otherwise the tab stays in the background and
    // the reply says so (#43). `bringToFront` is the explicit opt-in for the
    // cases that need the tab truly shown (native keyboard input, screenshot):
    // it activates the tab and raises its window.
    const target = await chrome.tabs.get(p.tabId);
    const [active] = await chrome.tabs.query({ active: true, windowId: target.windowId });
    const alreadyActive = active?.id === p.tabId;
    const userIsOnAgentTab = active?.id !== undefined && tabOwner.get(active.id) === clientId;
    const force = p.bringToFront === true;
    if (!alreadyActive && (force || userIsOnAgentTab)) {
      await chrome.tabs.update(p.tabId, { active: true });
    }
    if (force) await chrome.windows.update(target.windowId, { focused: true });
    const [now] = await chrome.tabs.query({ active: true, windowId: target.windowId });
    return {
      tabId: p.tabId,
      activated: now?.id === p.tabId,
      windowFocused: force,
      userTabActive: !(now?.id !== undefined && tabOwner.get(now.id) === clientId),
    };
  },
  close_all_tabs: async (p) => closeAllTabs(requireClientId(p)),
  close_tab: async (p) => {
    const clientId = requireClientId(p);
    assertOwned(clientId, p.tabId);
    // Closing a tab the user opened would destroy their work, so an adopted tab
    // is released instead. The reply says which happened.
    if (clientState(clientId).adopted.has(p.tabId)) return releaseTab(clientId, p.tabId);
    await noteClosed(clientId, p.tabId, "close_tab");
    forgetTab(clientId, p.tabId);
    await persistOwnedState();
    await chrome.tabs.remove(p.tabId);
    return { closed: p.tabId };
  },
  navigate: async (p) => {
    validateReadiness(p, true);
    const clientId = requireClientId(p);
    assertOwned(clientId, p.tabId);
    // Navigating closes an open dialog as dismissed (checked on Chrome 151), so
    // a confirm or an "unsaved changes" prompt would be answered without anyone
    // deciding to. The agent answers it first, explicitly.
    if (dialogs.has(p.tabId)) throw dialogPendingError(p.tabId, dialogs.get(p.tabId));
    const action = p.action ?? "url";
    if (!["url", "back", "forward", "reload"].includes(action)) throw new Error("action must be url, back, forward or reload");
    if (action === "url") {
      if (typeof p.url !== "string" || !p.url) throw new Error("url is required to load a page (or pass action back, forward or reload)");
      await checkSite(clientId, p.url, p.sites, "open");
      await chrome.tabs.update(p.tabId, { url: p.url });
      return withState(p, { tabId: p.tabId, url: p.url, action, text: `navigated tab ${p.tabId} to ${p.url}` });
    }
    if (p.url !== undefined) throw new Error(`url is only for action url, not ${action}`);
    return withState(p, await moveInHistory(clientId, p, action));
  },
  snapshot: async (p) => {
    validateReadiness(p);
    const clientId = await requireTab(p, "read");
    const readiness = hasWait(p) ? await waitForReadiness(p) : undefined;
    await checkTab(clientId, p.tabId, p.sites, "read");
    const state = p.query !== undefined ? await snapshotQuery(p.tabId, p)
      : await snapshot(p.tabId, { offset: p.offset, limit: p.limit, access: p });
    return readiness ? { ...state, readiness } : state;
  },
  read: async (p) => {
    await requireTab(p, "read");
    return readPage(p.tabId, { query: p.query, maxChars: p.maxChars, offset: p.offset, includeLinks: p.includeLinks, access: p });
  },
  click: async (p) => {
    validateReadiness(p, true);
    const clientId = await requireTab(p, "click in");
    noteAgentInput(clientId, p.tabId);
    const how = clickHow(p);
    const result = p.index !== undefined ? await clickElement(p.tabId, p.index, p, how) : await clickAt(p.tabId, p.x, p.y, how);
    if (!result.jsDialog) settleAfterClick(p.tabId);
    return withState(p, result);
  },
  type: async (p) => {
    validateReadiness(p, true);
    await requireTab(p, "type in");
    return withState(p, await typeText(p.tabId, p.text));
  },
  press: async (p) => {
    validateReadiness(p, true);
    const clientId = await requireTab(p, "press keys in");
    noteAgentInput(clientId, p.tabId);
    return withState(p, await pressKey(p.tabId, p.key, p.modifiers));
  },
  fill: async (p) => {
    validateReadiness(p, true);
    const clientId = await requireTab(p, "type in");
    noteAgentInput(clientId, p.tabId);
    return withState(p, await fillElement(p.tabId, p.index, p.text, p));
  },
  select_option: async (p) => {
    validateReadiness(p, true);
    const clientId = await requireTab(p, "choose an option in");
    noteAgentInput(clientId, p.tabId);
    return withState(p, await selectOption(p.tabId, p.index, p.values, p));
  },
  hover: async (p) => {
    validateReadiness(p, true);
    await requireTab(p, "point at");
    const result = p.index !== undefined ? await hoverElement(p.tabId, p.index, p) : await hoverAt(p.tabId, p.x, p.y);
    return withState(p, result);
  },
  upload_file: async (p) => {
    validateReadiness(p, true);
    const clientId = await requireTab(p, "upload files to");
    noteAgentInput(clientId, p.tabId);
    return withState(p, await uploadFiles(p.tabId, p.index, p.paths, p));
  },
  screenshot: async (p) => {
    await requireTab(p, "look at");
    if (p.fullPage !== undefined && typeof p.fullPage !== "boolean") throw new Error("full_page must be true or false");
    if (p.fullPage === true && p.index !== undefined) throw new Error("give full_page or index, not both");
    return screenshot(p.tabId, { format: p.format, quality: p.quality, maxWidth: p.maxWidth, fullPage: p.fullPage === true, index: p.index, access: p });
  },
  handle_dialog: async (p) => {
    await requireTab(p, "answer a dialog on");
    return handleDialog(p.tabId, { action: p.action, promptText: p.promptText, dialogId: p.dialogId });
  },
  page_errors: async (p) => {
    await requireTab(p, "read");
    // Watching for failed requests starts when the agent attaches. A tab it has
    // not attached to yet (just taken over, or never acted on) is attached now;
    // that reads nothing from the page and does not navigate, reload or show
    // the tab. What Log.enable replays arrives during the Runtime replay wait.
    const fresh = !attached.has(p.tabId);
    if (fresh) await withDeadline(attach(p.tabId), "attaching to the tab");
    return pageProblems(p.tabId, fresh);
  },
  scroll: async (p) => {
    validateReadiness(p, true);
    const clientId = await requireTab(p, "scroll in");
    noteAgentInput(clientId, p.tabId);
    return withState(p, await scrollTab(p.tabId, p));
  },
  drag: async (p) => {
    validateReadiness(p, true);
    const clientId = await requireTab(p, "drag in");
    noteAgentInput(clientId, p.tabId);
    return withState(p, await dragInTab(p.tabId, p));
  },
  console: async (p) => {
    await requireTab(p, "read");
    return consoleMessages(p.tabId, p);
  },
  network: async (p) => {
    await requireTab(p, "read");
    return networkRequests(p.tabId, p);
  },
  evaluate: async (p) => {
    await requireTab(p, "run code in");
    return evaluateInTab(p.tabId, p);
  },
  download: async (p) => {
    const clientId = await requireTab(p, "download from");
    return downloadInTab(clientId, p);
  },
  list_downloads: async (p) => listDownloads(requireClientId(p), p),
  request_credentials: async (p) => {
    const clientId = await requireTab(p, "sign in to");
    return requestCredentials(clientId, p);
  },
};

async function handleCommand(msg, replyPort) {
  await ensureStateReady();
  const { id, command, params: raw = {} } = msg || {};
  // MCP clients may send null for an optional argument they did not set, and
  // the hosts pass it through; null means absent everywhere below.
  const params = Object.fromEntries(Object.entries(raw ?? {}).filter(([, value]) => value !== null));
  try {
    const processId = requireClientId(params);
    if (command === "close_client_tabs") {
      // Snapshot queues too: an open may be waiting to create its client state.
      const keys = new Set([...clients.keys(), ...commandQueues.keys()]);
      const owned = [...keys].filter((key) => key === processId ||
        clients.get(key)?.processId === processId);
      const results = await Promise.all(owned.map((key) => enqueue(key, () => closeAllTabs(key, "server_exit"))));
      return reply(replyPort, id, { closed: results.reduce((n, r) => n + r.closed, 0),
        released: results.reduce((n, r) => n + r.released, 0) });
    }
    const handler = handlers[command];
    if (!handler) throw new Error(`unknown command: ${command}`);
    const sessionId = params.sessionId;
    if (sessionId !== undefined && (typeof sessionId !== "string" ||
        !sessionId.trim() || sessionId.length > 128)) {
      throw new Error("session_id must be a nonblank string of at most 128 characters");
    }
    // JSON tuple encoding prevents session ids from colliding across processes.
    const clientId = sessionId === undefined ? processId : JSON.stringify([processId, sessionId]);
    // Queued behind a command that is stuck, this call would only time out in
    // turn, minutes of identical timeouts with no cause given (#56). Say which
    // command holds the task instead, at once.
    const busy = running.get(clientId);
    // Behind a prompt the user has not answered yet, this call would wait for
    // the user and then time out with no cause given (#103).
    if (busy?.promptSince !== undefined) {
      throw new Error(
        `not started: this task's earlier ${busy.command} is waiting for the user to answer its prompt in ` +
          `Chrome (open ${Math.round((Date.now() - busy.promptSince) / 1000)} s), and the task's calls run in ` +
          "order. Wait for that call to return, or use another session_id for other work meanwhile",
      );
    }
    if (busy && Date.now() - busy.since > STUCK_COMMAND_MS && prompts.size === 0) {
      throw new Error(
        `not started: this task's earlier ${busy.command} has been waiting on Chrome for ` +
          `${Math.round((Date.now() - busy.since) / 1000)} s and still holds the task. The extension is ` +
          "connected; that tab's page is not answering. Try again shortly, or use another session_id for other work",
      );
    }
    const state = clientState(clientId);
    state.processId = processId;
    state.sessionId = sessionId ?? null;
    const result = await enqueue(clientId, async () => {
      // A preceding cleanup may have removed the state while this waited.
      Object.assign(clientState(clientId), { processId, sessionId: sessionId ?? null });
      const entry = { command, since: Date.now() };
      running.set(clientId, entry);
      try {
        // Another click checks its own target; anything else looks at the page
        // or goes to what has focus, so the last click settles first.
        if (command !== "click") await clickSettled(params.tabId);
        return await handler({ ...params, clientId });
      } finally {
        if (running.get(clientId) === entry) running.delete(clientId);
      }
    });
    reply(replyPort, id, result);
  } catch (e) {
    replyError(replyPort, id, e && e.message ? e.message : e);
  }
}

chrome.tabs.onCreated.addListener(claimChildTab);

chrome.tabs.onRemoved.addListener((tabId) => {
  siteFavicons.delete(tabId);
  agentInputAt.delete(tabId);
  forgetPage(tabId);
  forgetFrames(tabId);
  if (!tabOwner.has(tabId) && !attached.has(tabId)) return;
  const clientId = tabOwner.get(tabId);
  // The agent's own closes forget the tab first, so an owned tab that goes
  // here was closed by the user, the page or Chrome. Its title and address
  // are gone with it. An adopted tab was the user's to close.
  if (clientId && !clients.get(clientId)?.adopted.has(tabId)) {
    void noteClosed(clientId, tabId, "outside", { title: "", url: "" });
  }
  if (clientId) {
    const state = clients.get(clientId);
    state?.tabs.delete(tabId);
    state?.adopted.delete(tabId);
  }
  tabOwner.delete(tabId);
  attached.delete(tabId);
  void persistOwnedState();
});

void ensureStateReady().then(connect);
