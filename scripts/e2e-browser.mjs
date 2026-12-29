#!/usr/bin/env node
// End-to-end check of the browser tools against a real Chrome, isolated from
// the user's own: a throwaway Chrome for Testing profile, an extension build
// with its own native-messaging host name, and a server running under its own
// identity (support dir, bridge socket). Nothing the user's Chrome or another
// Computer Use server is using is touched.
//
//   node scripts/e2e-browser.mjs --server <munim-computer-use binary> --chrome <Chrome for Testing binary>
//       [--headed] [--shots <dir>]
//
// Chrome for Testing is the one to use: branded Chrome ignores --load-extension.
// Playwright caches one (`npx playwright install chromium`).
//
// It serves a small site on 127.0.0.1, then checks page reading, return_state,
// that password values never reach the model, the credential prompt (answered
// the way a person would, by typing into the prompt window), and site rules.
// Exit code 0 means every check passed.

import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const argv = process.argv.slice(2);
const option = (name) => {
  const at = argv.indexOf(name);
  return at >= 0 ? argv[at + 1] : undefined;
};
const serverBinary = option("--server");
const chromeBinary = option("--chrome");
if (!serverBinary || !chromeBinary) {
  console.error("usage: node scripts/e2e-browser.mjs --server <binary> --chrome <Chrome for Testing binary> [--headed]");
  process.exit(2);
}

const HOST = "com.munimtech.cu_e2e";
const SECRET = "correct-horse-battery-staple";
const PREFILLED = "PREFILLED-VALUE-MUST-NOT-LEAK";
const sleep = (ms) => new Promise((resume) => setTimeout(resume, ms));

// Short base path: a Unix socket path must fit in 104 bytes on macOS.
const root = fs.mkdtempSync(path.join(os.platform() === "win32" ? (process.env.TMPDIR || os.tmpdir()) : "/tmp", "cu-e2e-"));
const children = [];
function cleanup() {
  for (const child of children) {
    try {
      // Each POSIX child owns an isolated process group, including Chromium's
      // renderers and native hosts. Killing just its launcher leaves writers.
      if (os.platform() === "win32") child.kill("SIGKILL");
      else process.kill(-child.pid, "SIGKILL");
    } catch {}
  }
  // Chrome's children may still be exiting after SIGKILL; retry filesystem races.
  fs.rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
process.on("exit", cleanup);

// ── the site ────────────────────────────────────────────────────────────────

const article = [
  "<h1>Field guide</h1>",
  "<p>Introductory paragraph about the guide.</p>",
  "<h2>Pricing</h2>",
  "<p>The Pro plan costs $20 a month.</p>",
  ...Array.from({ length: 40 }, (_, i) => `<p>Filler paragraph number ${i} with some words in it.</p>`),
  "<h2>Contact</h2><p>Write to the team.</p>",
  '<a href="/next">Next page</a>',
].join("\n");
const pages = {
  "/tools19": `<title>Tools 0.19</title><body style="margin:0;font:16px sans-serif">
    <p id="loading">Loading…</p>
    <button id="dbl" style="padding:20px">Double me</button> <span id="dblout">none</span>
    <a href="/report.txt">Get the report</a>
    <div id="feed"></div>
    <script>
      setTimeout(() => document.getElementById('loading').remove(), 700);
      dbl.addEventListener('dblclick', () => dblout.textContent = 'double-clicked');
      for (let i = 1; i <= 80; i++) { const d = document.createElement('div'); d.textContent = 'Row ' + i; d.style.height = '40px'; feed.append(d); }
      console.warn('tools19 warning');
      fetch('/tools19-data?key=SECRET').catch(() => {});
    </script>`,
  "/spa": `<title>Delayed dialog</title><button id="open">Open dialog</button><script>
    window.clicks = 0;
    document.getElementById('open').onclick = () => {
      window.clicks++;
      setTimeout(() => {
        const modal = document.createElement('div');
        modal.setAttribute('role', 'dialog');
        modal.innerHTML = '<h1>Connect your Domain</h1><input aria-label="Domain"><button>Next</button>';
        document.body.append(modal);
      }, 1100);
    };
  </script>`,
  "/article": `<title>Article</title>${article}`,
  "/login": `<title>Sign in</title>
    <form onsubmit="event.preventDefault(); document.title = 'Signed in as ' + email.value;">
      <label for="email">Email</label><input id="email" type="email">
      <label for="pw">Password</label><input id="pw" type="password" value="${PREFILLED}">
      <button id="go">Sign in</button>
    </form>
    <a href="/next">Next page</a>`,
  "/next": "<title>Next</title><h1>You made it</h1><button>Continue</button>",
  // #63: Fathom's call page is Stencil web components, each kept
  // visibility: hidden until its first drawn frame hydrates it.
  "/stencil": `<title>Recording</title><style>call-page{visibility:hidden}.hydrated{visibility:inherit}</style>
    <call-page><h1>Weekly sync</h1><button>Rename</button></call-page>
    <script>requestAnimationFrame(() => document.querySelector('call-page').classList.add('hydrated'));</script>`,
  // A click presses as soon as the pointer is seen over its target, before the
  // page's own hover handlers have run: what they do must still come first.
  "/hoverclick": `<title>Hover then click</title><style>
      body > * { position: absolute } #row { left: 10px; top: 10px; padding: 10px }
      #del { opacity: 0 } #row:hover #del { opacity: 1 }
    </style>
    <div id="row">Row <button id="del">Delete row</button></div>
    <button id="mover" style="left:10px;top:80px">Runaway</button>
    <button id="victim" style="left:10px;top:120px">Covered on hover</button>
    <button id="menu" style="left:10px;top:160px">Products</button><button id="item" style="left:120px;top:160px" hidden>Laptops</button>
    <button id="late" style="left:10px;top:200px">Save</button>
    <button id="ask" style="left:10px;top:240px">Ask</button><script>
    window.got = [];
    const byId = (id) => document.getElementById(id);
    addEventListener('click', (e) => got.push([e.target.id, e.isTrusted]), true);
    byId('mover').onmouseover = () => { byId('mover').style.left = '400px'; };
    byId('victim').onmouseover = () => {
      const cover = document.createElement('div');
      cover.id = 'cover';
      cover.style.cssText = 'position:fixed;left:0;top:115px;width:300px;height:35px;background:#fff';
      document.body.append(cover);
      setTimeout(() => cover.remove(), 1500);
    };
    byId('menu').onmouseover = () => { byId('item').hidden = false; };
    byId('late').onclick = () => requestAnimationFrame(() => { byId('late').textContent = 'Saved'; });
    byId('ask').onclick = () => { confirm('Really?'); };
  </script>`,
  // Issue #42: a menu that, like Gmail's, opens only for a press that carries
  // the left button's state. Every press event is logged with its metadata.
  "/press": `<title>Press</title><button id="more" aria-label="More message options">More</button>
    <div id="menu" role="menu" hidden><div role="menuitem">Report</div></div><script>
    window.presses = [];
    const more = document.getElementById('more');
    more.addEventListener('pointerdown', (e) => presses.push(['pointerdown', e.isTrusted, e.buttons, e.pointerType]));
    more.addEventListener('mousedown', (e) => {
      presses.push(['mousedown', e.isTrusted, e.buttons, e.detail]);
      if (e.buttons === 1) document.getElementById('menu').hidden = false;
    });
    more.addEventListener('mouseup', (e) => presses.push(['mouseup', e.isTrusted, e.buttons, e.detail]));
    more.addEventListener('click', (e) => presses.push(['click', e.isTrusted, e.detail, e.pointerType]));
  </script>`,
};
// Background editing: a button that, like an Angular Material one, ignores
// synthetic clicks; fields of every kind, some inside a web component; and
// rows of a table, an ARIA grid and custom elements, as a users list has.
const LONG_TEXT = Array.from({ length: 32 }, (_, i) => `Line ${i} of the old description, long enough to matter.`).join("\n");
pages["/editor"] = `<title>Editor</title>
  <button id="edit">Edit</button>
  <div id="dialog" role="dialog" hidden><h2>Edit details</h2><button id="save">Save</button></div>
  <input id="name" aria-label="Name" value="Old name">
  <textarea id="about" aria-label="About">${LONG_TEXT}</textarea>
  <div id="rich" contenteditable="true" aria-label="Rich">Old <b>rich</b> text</div>
  <x-field></x-field>
  <input id="code" aria-label="Code" maxlength="4">
  <input id="locked" aria-label="Locked" value="keep">
  <table><tr><th>Name</th><th>Role</th></tr><tr><td>Cara</td><td>Owner</td></tr></table>
  <div role="grid"><div role="row"><div role="gridcell">Ben</div><div role="gridcell">Viewer</div></div></div>
  <x-list><x-row id="ana" style="display:block;cursor:pointer"><x-cell>Ana</x-cell> <x-cell>Admin</x-cell></x-row></x-list>
  <script>
    window.events = [];
    window.rowClicks = [];
    for (const type of ['beforeinput', 'input']) addEventListener(type, (e) => events.push([type, e.isTrusted]), true);
    document.getElementById('edit').addEventListener('click', (e) => {
      if (e.isTrusted) document.getElementById('dialog').hidden = false;
    });
    document.getElementById('ana').addEventListener('click', (e) => rowClicks.push(e.isTrusted));
    document.getElementById('locked').addEventListener('beforeinput', (e) => e.preventDefault());
    customElements.define('x-field', class extends HTMLElement {
      constructor() {
        super();
        this.attachShadow({ mode: 'open' }).innerHTML =
          '<input id="inner" aria-label="Shadow input" value="shadow old">' +
          '<div id="innerRich" contenteditable="true" aria-label="Shadow rich">shadow rich old</div>';
      }
    });
  </script>`;
// Play Console's permissions dialog, reduced: Admin at the top, the rest in
// a scrolled list as Material checkboxes (a pointer-cursor wrapper, a hidden
// native input, the text beside it), one hidden behind a banner.
const permission = (id, text) =>
  `<div class="mat-checkbox" style="cursor:pointer;display:flex;gap:6px;align-items:center;height:40px">` +
  `<span style="position:relative;width:18px;height:18px;border:2px solid #555">` +
  `<input type="checkbox" id="${id}" style="position:absolute;inset:0;margin:0;opacity:0;cursor:pointer"></span>` +
  `<span>${text}</span></div>`;
pages["/perms"] = `<title>Permissions</title>
  <div role="dialog" aria-modal="true" style="position:fixed;inset:20px;background:white;display:flex;flex-direction:column">
    <h2>Manage permissions</h2>
    ${permission("admin", "Admin (all permissions)")}
    <div id="list" style="overflow:auto;height:200px;border:1px solid #ccc">
      ${Array.from({ length: 30 }, (_, i) => permission(`p${i}`, `Permission ${i}`)).join("")}
    </div>
    <label><input type="checkbox" id="labelled" disabled checked> Labelled and locked</label>
    <div role="checkbox" aria-checked="true" tabindex="0" aria-labelledby="ariaName">x</div><span id="ariaName">Aria named</span>
    <div id="banner" style="position:absolute;left:0;right:0;bottom:0;height:140px;background:#fee;z-index:5">Unsaved changes</div>
  </div>
  <script>
    // The last permissions sit under the banner whatever the scroll.
    document.getElementById('list').style.height = '320px';
  </script>`;
// A support page that embeds its chat from another site, the way Stripe's
// support page embeds "Support Widget": the chat is a cross-origin frame
// (localhost vs 127.0.0.1 are different sites, so Chrome runs it in its own
// process), and the page also has a same-site frame.
pages["/support"] = `<title>Support</title><h1>Contact support</h1><button>Top button</button>
  <iframe title="Support Widget" src="OTHER/chat" style="width:520px;height:360px;margin:20px 0 0 60px;border:4px solid #888;padding:6px"></iframe>
  <iframe src="/faq" style="width:300px;height:120px"></iframe>`;
pages["/chat"] = `<title>Support Conversations Widget</title><div id="log"><p>Hello from the assistant. How can I help?</p></div>
  <textarea id="msg" aria-label="Message"></textarea><button id="send">Send</button><script>
  window.sends = [];
  document.getElementById('send').addEventListener('click', (e) => {
    const msg = document.getElementById('msg');
    window.sends.push([e.isTrusted, msg.value]);
    const mine = document.createElement('p');
    mine.textContent = 'You: ' + msg.value;
    document.getElementById('log').append(mine);
    msg.value = '';
    setTimeout(() => {
      const reply = document.createElement('p');
      reply.className = 'reply';
      reply.textContent = 'Assistant: thanks, a specialist will follow up.';
      document.getElementById('log').append(reply);
    }, 400);
  });
</script>`;
pages["/faq"] = "<title>FAQ</title><p>Questions and answers</p><button>Open FAQ</button>";
pages["/user"] = "<title>User window</title><h1>The user's own page</h1><textarea id=\"mine\" aria-label=\"Mine\"></textarea>";
// #67: file inputs as sites build them: plain ones, one taking several files,
// one hidden behind a styled label and one hidden behind a button that opens
// it from script. The page logs every input/change event and what it saw.
pages["/upload"] = `<title>Upload</title>
  <form id="form" action="/next" method="post" enctype="multipart/form-data">
    <label for="one">Resume</label><input id="one" type="file" name="resume">
    <label for="many">Attachments</label><input id="many" type="file" name="attachments" multiple>
    <label for="photo" style="cursor:pointer;display:inline-block;padding:8px;border:1px solid #888">Choose photo</label>
    <input id="photo" type="file" name="photo" style="display:none">
    <button type="button" id="pick">Add document</button><input id="doc" type="file" name="doc" hidden aria-label="Document">
    <label for="drop">Paste, drop, or click to add files</label><input id="drop" type="file" multiple>
    <label for="swap">Add images</label><input id="swap" type="file" multiple>
    <button id="send">Send</button>
  </form>
  <p id="status">nothing yet</p>
  <script>
    window.changes = [];
    window.submitted = false;
    for (const input of document.querySelectorAll('input[type=file]')) {
      input.addEventListener('input', (e) => changes.push(['input', input.id, e.isTrusted]));
      input.addEventListener('change', (e) => {
        const files = [...input.files];
        changes.push(['change', input.id, e.isTrusted, files.map((file) => file.name)]);
        document.getElementById('status').textContent = input.id + ': ' + files.map((file) => file.name + ' (' + file.size + ' bytes)').join(', ');
      });
    }
    document.getElementById('pick').onclick = () => document.getElementById('doc').click();
    // #89: inputs that upload as soon as files are picked, as GitHub's comment
    // box does: read the files in the change handler, then empty the input,
    // or swap it for a fresh one.
    window.uploaded = [];
    document.getElementById('drop').addEventListener('change', (e) => {
      uploaded.push(...[...e.target.files].map((file) => file.name));
      e.target.value = '';
    });
    document.getElementById('swap').addEventListener('change', (e) => {
      uploaded.push(...[...e.target.files].map((file) => file.name));
      const fresh = e.target.cloneNode();
      e.target.replaceWith(fresh);
    });
    document.getElementById('form').addEventListener('submit', () => { window.submitted = true; });
  </script>`;
// Native selects, which Chrome draws outside the page, and a menu that opens
// on hover (by CSS and by a mouseenter handler). The page logs what it saw.
pages["/choose"] = `<title>Choose</title>
  <style>#sub { display: none } #products:hover #sub { display: block }</style>
  <nav><div id="products" role="button" aria-haspopup="true" tabindex="0">Products<div id="sub"><a href="#laptops">Laptops</a></div></div>
    <button id="help">Help</button><div id="tip" hidden><a href="#docs">Docs</a></div></nav>
  <label for="size">Size</label><select id="size" name="size"><option value="s">Small</option><option value="m" selected>Medium</option><option value="l">Large</option><option value="xl" disabled>Extra large</option></select>
  <label for="colors">Colors</label><select id="colors" multiple><option>Red</option><option>Green</option><option>Blue</option></select>
  <script>
    window.events = [];
    for (const id of ['size', 'colors']) {
      const el = document.getElementById(id);
      el.addEventListener('input', () => events.push(['input', id]));
      el.addEventListener('change', () => events.push(['change', id, [...el.selectedOptions].map((o) => o.value)]));
    }
    window.hovers = [];
    document.getElementById('help').addEventListener('mouseenter', (e) => {
      hovers.push(['mouseenter', e.isTrusted]);
      document.getElementById('tip').hidden = false;
    });
    document.getElementById('help').addEventListener('mousedown', () => hovers.push(['mousedown']));
  </script>`;
// #66: JavaScript dialogs. Each button's result lands in the title, which a
// snapshot shows once the dialog is answered.
pages["/dialogs"] = `<title>Dialogs</title>
  <button onclick="alert('Saved'); document.title = 'after alert'">Alert</button>
  <button onclick="document.title = 'confirm ' + confirm('Delete the draft?')">Confirm</button>
  <button onclick="document.title = 'prompt ' + prompt('Name the list', 'Groceries')">Prompt</button>
  <button onclick="const first = confirm('Discard changes?'); alert('Then this one'); document.title = 'chain ' + first">Chain</button>`;
// #65: an exception, a console error and two failed requests whose URLs carry
// values that must not reach the model.
pages["/broken"] = `<title>Broken</title><img src="/missing.png?token=SECRET-IN-QUERY">
  <script>
    fetch('/api/fail?session=SECRET-IN-QUERY#frag').catch(() => {});
    console.error('render failed');
    setTimeout(() => { null.boom; }, 50);
  </script>`;
pages["/clean"] = "<title>Clean</title><h1>Nothing wrong here</h1><script>console.log('just chatter')</script>";
pages["/probe"] = `<title>Probe</title><button>Go</button><script>
    window.probed = 0;
    setInterval(() => {
      const error = new Error('probe');
      Object.defineProperty(error, 'stack', { get() { window.probed++; return ''; } });
      console.debug(error);
    }, 200);
  </script>`;
const site = http.createServer((req, res) => {
  const route = req.url.split("?")[0];
  // No icon, and no error for it: a clean page must have no failed requests.
  if (route === "/favicon.ico") return res.writeHead(204).end();
  if (route === "/report.txt") {
    return res.writeHead(200, { "content-type": "text/plain", "content-disposition": 'attachment; filename="report.txt"' }).end("e2e report\n");
  }
  if (route === "/api/fail") return res.writeHead(500, { "content-type": "text/plain" }).end("failed");
  const body = pages[route]?.replaceAll("OTHER/", `http://localhost:${site.address().port}/`);
  res.writeHead(body ? 200 : 404, { "content-type": "text/html; charset=utf-8" });
  res.end(body ? `<!doctype html><meta charset="utf-8">${body}` : "not found");
});
await new Promise((resolve) => site.listen(0, "127.0.0.1", resolve));
const base = `http://127.0.0.1:${site.address().port}`;
const otherBase = `http://localhost:${site.address().port}`;

// ── extension, host manifest, identity ──────────────────────────────────────

const extensionDir = path.join(root, "extension");
const built = JSON.parse(
  execFileSync(process.execPath, [path.join(here, "build-extension.mjs"), "--out", extensionDir, "--host", HOST], {
    encoding: "utf8",
  }),
);
const userDataDir = path.join(root, "chrome");
// Downloads land in the run's scratch folder, never the user's own Downloads.
const downloadDir = path.join(root, "downloads");
fs.mkdirSync(downloadDir, { recursive: true });
fs.mkdirSync(path.join(userDataDir, "Default"), { recursive: true });
fs.writeFileSync(path.join(userDataDir, "Default", "Preferences"),
  JSON.stringify({ download: { default_directory: downloadDir, prompt_for_download: false, directory_upgrade: true } }));
const profilePath = path.join(root, "profile.json");
fs.writeFileSync(
  profilePath,
  JSON.stringify({
    name: "cu-e2e",
    supportDir: path.join(root, "support"),
    bridgeSocket: path.join(root, "b.sock"),
    nativeHostNames: [HOST],
    extensionIds: [built.extensionId],
  }),
);
const wrapper = path.join(root, "native-host");
fs.writeFileSync(wrapper, `#!/bin/sh\nexec '${serverBinary}' --profile '${profilePath}' native-host\n`, { mode: 0o755 });
// With --user-data-dir, Chrome reads user-level host manifests from inside it.
fs.mkdirSync(path.join(userDataDir, "NativeMessagingHosts"), { recursive: true });
fs.writeFileSync(
  path.join(userDataDir, "NativeMessagingHosts", `${HOST}.json`),
  JSON.stringify({ name: HOST, description: "Computer Use e2e", path: wrapper, type: "stdio", allowed_origins: [`chrome-extension://${built.extensionId}/`] }),
);
const policyPath = path.join(root, "policy.json");

// ── the MCP server ──────────────────────────────────────────────────────────

const server = spawn(serverBinary, ["--profile", profilePath], {
  detached: os.platform() !== "win32",
  env: { ...process.env, COMPUTER_USE_POLICY: policyPath },
  stdio: ["pipe", "pipe", "pipe"],
});
children.push(server);
let serverLog = "";
server.stderr.on("data", (chunk) => (serverLog += chunk));
let buffer = "";
const waiting = new Map();
server.stdout.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    if (!line.trim()) continue;
    const message = JSON.parse(line);
    waiting.get(message.id)?.(message);
    waiting.delete(message.id);
  }
});
let nextId = 1;
function rpc(method, params = {}) {
  const id = nextId++;
  server.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
  return new Promise((resolve) => waiting.set(id, resolve));
}
// Every browser call carries a session id. Besides isolating the run, that
// makes the macOS server refuse outright when the extension is not connected,
// instead of falling back to AppleScript — which drives the user's real Chrome.
const SESSION = "e2e";
async function tool(name, args = {}) {
  if (name.startsWith("browser_")) args = { session_id: SESSION, ...args };
  const reply = await rpc("tools/call", { name, arguments: args });
  const text = reply.result?.content?.[0]?.text ?? JSON.stringify(reply);
  return { text, isError: reply.result?.isError === true };
}
async function ok(name, args) {
  const result = await tool(name, args);
  if (result.isError) throw new Error(`${name} failed: ${result.text}`);
  return result.text;
}

await rpc("initialize", { protocolVersion: "2025-11-25", capabilities: {}, clientInfo: { name: "e2e", version: "0" } });

// ── Chrome ──────────────────────────────────────────────────────────────────

const chromeArgs = [
  `--user-data-dir=${userDataDir}`,
  `--load-extension=${extensionDir}`,
  `--disable-extensions-except=${extensionDir}`,
  "--remote-debugging-port=0",
  // Without this, a fresh profile on macOS waits forever on a Keychain prompt
  // for "Chrome Safe Storage" and never opens its DevTools port.
  "--use-mock-keychain",
  "--no-first-run",
  "--no-default-browser-check",
  "--disable-features=DisableLoadExtensionCommandLineSwitch",
  argv.includes("--headed") ? "--window-position=40,40" : "--headless=new",
  // Ubuntu 23.10+ blocks the unprivileged user namespaces Chrome's sandbox
  // needs ("No usable sandbox"). This browser only ever loads the local test
  // site, so running it unsandboxed is fine.
  ...(os.platform() === "linux" ? ["--no-sandbox"] : []),
  "about:blank",
];
const chrome = spawn(chromeBinary, chromeArgs, { detached: os.platform() !== "win32", stdio: ["ignore", "ignore", "pipe"] });
children.push(chrome);
let chromeLog = "";
chrome.stderr.on("data", (chunk) => (chromeLog += chunk));
// Chrome writes the port it picked to DevToolsActivePort in the profile.
let devtoolsPort;
for (let attempt = 0; attempt < 200 && !devtoolsPort; attempt++) {
  try {
    devtoolsPort = Number(fs.readFileSync(path.join(userDataDir, "DevToolsActivePort"), "utf8").split("\n")[0]);
  } catch {
    await sleep(100);
  }
}
if (!devtoolsPort) throw new Error(`Chrome did not start:\n${chromeLog}`);

/** One command on a DevTools socket, answered with the whole reply message. */
async function devtools(socketUrl, method, params) {
  const socket = new WebSocket(socketUrl);
  await new Promise((resolve) => socket.addEventListener("open", resolve, { once: true }));
  const answer = new Promise((resolve) =>
    socket.addEventListener("message", (event) => {
      const message = JSON.parse(event.data);
      if (message.id === 1) resolve(message);
    }),
  );
  socket.send(JSON.stringify({ id: 1, method, params }));
  const reply = await answer;
  socket.close();
  return reply;
}
/** Evaluate in the first DevTools target whose URL matches. */
async function evaluateIn(match, expression, method = "Runtime.evaluate") {
  for (let attempt = 0; attempt < 100; attempt++) {
    const targets = await (await fetch(`http://127.0.0.1:${devtoolsPort}/json`)).json();
    const target = targets.find((entry) => match(entry.url));
    if (target) {
      const params = method === "Runtime.evaluate" ? { expression, awaitPromise: true, returnByValue: true } : expression;
      const reply = await devtools(target.webSocketDebuggerUrl, method, params);
      return method === "Runtime.evaluate" ? reply.result?.result?.value : reply.result;
    }
    await sleep(100);
  }
  throw new Error("no DevTools target matched");
}
/** One command on the browser-wide DevTools session (windows, targets). */
async function browserCommand(method, params = {}) {
  const { webSocketDebuggerUrl } = await (await fetch(`http://127.0.0.1:${devtoolsPort}/json/version`)).json();
  const reply = await devtools(webSocketDebuggerUrl, method, params);
  return reply.result ?? reply.error;
}
/**
 * One Runtime.evaluate in one target, or null if it errors, closes, or stays
 * silent for two seconds: a target that has already gone away can accept the
 * socket and then never answer, and waiting on it hung the whole run.
 */
function evaluateTarget(webSocketUrl, expression) {
  return new Promise((resolve) => {
    const socket = new WebSocket(webSocketUrl);
    const done = (value) => {
      clearTimeout(timer);
      try {
        socket.close();
      } catch {}
      resolve(value);
    };
    const timer = setTimeout(() => done(null), 2000);
    socket.addEventListener("error", () => done(null), { once: true });
    socket.addEventListener("close", () => done(null), { once: true });
    socket.addEventListener("message", (event) => {
      const message = JSON.parse(event.data);
      if (message.id === 1) done(message.result?.result?.value ?? null);
    });
    socket.addEventListener(
      "open",
      () =>
        socket.send(
          JSON.stringify({ id: 1, method: "Runtime.evaluate", params: { expression, returnByValue: true } }),
        ),
      { once: true },
    );
  });
}

/**
 * Evaluate in every DevTools target whose URL matches, until one returns a
 * value other than null. A popup can list more than one target for the same
 * URL for a moment (the document it started with and the one it navigated
 * to), and only the live one has run its script, so the first match is not
 * necessarily the page on screen.
 */
async function evaluateInLive(match, expression) {
  let targets = [];
  for (let attempt = 0; attempt < 100; attempt++) {
    targets = await (await fetch(`http://127.0.0.1:${devtoolsPort}/json`)).json();
    for (const target of targets.filter((entry) => entry.type === "page" && match(entry.url))) {
      if (!target.webSocketDebuggerUrl) continue;
      const value = await evaluateTarget(target.webSocketDebuggerUrl, expression);
      if (value !== null) return value;
    }
    await sleep(100);
  }
  // Say what was there, so a CI failure shows whether the window never opened,
  // was already gone, or was open but never matched.
  const seen = targets.map((target) => `${target.type} ${target.url}`).join("; ");
  throw new Error(`no live DevTools target answered (last prompt ${lastPrompt}; targets: ${seen})`);
}
// Each prompt window is prompt.html#<id>, ids counting up. An answered one can
// linger in the target list for a moment, so always take the newest.
let lastPrompt = 0;
const promptId = (url) =>
  url.startsWith(`chrome-extension://${built.extensionId}/prompt.html#`) ? Number(url.split("#")[1]) : 0;
const isPrompt = (url) => promptId(url) > lastPrompt;
const shotsDir = option("--shots");
/** With --shots, save what the newest prompt window looks like. */
async function shootPrompt(name) {
  if (!shotsDir) return;
  fs.mkdirSync(shotsDir, { recursive: true });
  const shot = await evaluateIn(isPrompt, { format: "png" }, "Page.captureScreenshot");
  fs.writeFileSync(path.join(shotsDir, `${name}.png`), Buffer.from(shot.data, "base64"));
}
/** Evaluate in the prompt on screen (see evaluateInLive), then retire it. */
async function inNewPrompt(expression) {
  const value = await evaluateInLive(isPrompt, expression);
  const targets = await (await fetch(`http://127.0.0.1:${devtoolsPort}/json`)).json();
  lastPrompt = Math.max(lastPrompt, ...targets.map((target) => promptId(target.url)));
  return value;
}

// The extension connects when its service worker starts; wait for the bridge.
let connected = false;
for (let attempt = 0; attempt < 60 && !connected; attempt++) {
  connected = !(await tool("browser_list_tabs")).isError;
  if (!connected) await sleep(500);
}
if (!connected) {
  const targets = await (await fetch(`http://127.0.0.1:${devtoolsPort}/json`)).json().catch(() => []);
  console.error("targets:", targets.map((target) => `${target.type} ${target.url}`).join("\n  "));
  console.error("server stderr:\n" + serverLog);
  throw new Error("the extension never connected to the server");
}

// ── checks ──────────────────────────────────────────────────────────────────

const checks = [];
const check = (name, body) => checks.push([name, body]);
let tab;

check("tools/list advertises browser_read and browser_request_credentials", async () => {
  const reply = await rpc("tools/list");
  const names = reply.result.tools.map((entry) => entry.name);
  assert.equal(names.length, 61);
  for (const name of ["launch_app", "browser_select_option", "browser_hover"]) assert.ok(names.includes(name), `${name} is advertised`);
  assert.ok(names.includes("browser_screenshot"));
  assert.ok(names.includes("browser_read") && names.includes("browser_request_credentials"));
  assert.ok(names.includes("browser_handle_dialog") && names.includes("browser_page_errors"));
});

check("browser_read returns the page text with headings", async () => {
  const opened = await ok("browser_open_tab", { url: `${base}/article` });
  if (!/tab_id=\d+/.test(opened)) throw new Error(`open_tab said: ${opened}`);
  tab = Number(/tab_id=(\d+)/.exec(opened)[1]);
  await sleep(800);
  const text = await ok("browser_read", { tab_id: tab });
  assert.match(text, /^Article {2}\[/);
  assert.match(text, /# Field guide/);
  assert.match(text, /## Pricing\n+The Pro plan costs \$20 a month\./);
});

check("browser_read query narrows to matching lines under their heading", async () => {
  const text = await ok("browser_read", { tab_id: tab, query: "costs" });
  assert.match(text, /1 matching line/);
  assert.match(text, /## Pricing/);
  assert.doesNotMatch(text, /Filler paragraph number 30/);
});

check("browser_read chunks long pages and continues from offset", async () => {
  const first = await ok("browser_read", { tab_id: tab, max_chars: 200 });
  const offset = Number(/offset=(\d+)/.exec(first)[1]);
  assert.equal(offset, 200);
  const second = await ok("browser_read", { tab_id: tab, offset, max_chars: 200 });
  assert.match(second, /showing characters 200–400/);
});

check("browser_read include_links lists links", async () => {
  const text = await ok("browser_read", { tab_id: tab, include_links: true, query: "zzzz-none" });
  assert.match(text, new RegExp(`Next page {2}\\[${base}/next\\]`));
});

check("browser_click with return_state comes back with the next page", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: tab });
  const index = /\[(\d+)\] a "Next page"/.exec(snapshot)[1];
  const text = await ok("browser_click", { tab_id: tab, index: Number(index), return_state: true });
  assert.match(text, /page after the action/);
  assert.match(text, /Next {2}\[.*\/next\]/);
  assert.match(text, /button "Continue"/);
});

check("return_state waits for a delayed SPA dialog after exactly one click", async () => {
  await ok("browser_navigate", { tab_id: tab, url: `${base}/spa`, return_state: true });
  const snapshot = await ok("browser_snapshot", { tab_id: tab });
  const index = Number(/\[(\d+)\] button "Open dialog"/.exec(snapshot)[1]);
  const text = await ok("browser_click", {
    tab_id: tab, index, return_state: true, wait_for_selector: "[role=dialog] button", wait_timeout_ms: 3000,
  });
  assert.match(text, /readiness: met \(visible_selector/);
  assert.match(text, /button "Next"/);
  const counts = await evaluateIn((url) => url === `${base}/spa`, "[window.clicks, document.querySelectorAll('[role=dialog]').length, location.href]");
  assert.deepEqual(counts, [1, 1, `${base}/spa`]);
});

check("a timed-out SPA observation can be waited on without clicking again", async () => {
  await ok("browser_navigate", { tab_id: tab, url: `${base}/spa`, return_state: true });
  const snapshot = await ok("browser_snapshot", { tab_id: tab });
  const index = Number(/\[(\d+)\] button "Open dialog"/.exec(snapshot)[1]);
  const text = await ok("browser_click", {
    tab_id: tab, index, return_state: true, wait_for_selector: "[role=dialog] button", wait_timeout_ms: 0,
  });
  assert.match(text, /clicked in tab/);
  assert.match(text, /readiness: timeout/);
  const observed = await ok("browser_snapshot", { tab_id: tab, wait_for_selector: "[role=dialog] button", wait_timeout_ms: 3000 });
  assert.match(observed, /readiness: met/);
  assert.match(observed, /button "Next"/);
  assert.deepEqual(await evaluateIn((url) => url === `${base}/spa`, "[window.clicks, document.querySelectorAll('[role=dialog]').length]"), [1, 1]);
});

check("browser_navigate with return_state waits for the load", async () => {
  const text = await ok("browser_navigate", { tab_id: tab, url: `${base}/login`, return_state: true });
  assert.match(text, /Sign in {2}\[/);
  assert.match(text, /input\[password\]/);
});

check("a password field's value never appears in a snapshot", async () => {
  const text = await ok("browser_snapshot", { tab_id: tab });
  assert.match(text, /input\[password\]/);
  assert.ok(!text.includes(PREFILLED), text);
});

check("browser_request_credentials fills the page without returning the values", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: tab });
  const email = Number(/\[(\d+)\] input\[email\]/.exec(snapshot)[1]);
  const password = Number(/\[(\d+)\] input\[password\]/.exec(snapshot)[1]);
  const pending = tool("browser_request_credentials", {
    tab_id: tab,
    fields: [{ index: email }, { index: password }],
    reason: "Sign in to run the e2e check",
  });
  // Play the person: read what the prompt shows, type, press Fill in.
  const shown = await evaluateInLive(
    isPrompt,
    `document.querySelectorAll('input').length !== 2 ? null : {
      origin: document.getElementById('origin').textContent,
      reason: document.getElementById('reason').textContent,
      types: [...document.querySelectorAll('input')].map((i) => i.type),
    }`,
  );
  assert.equal(shown.origin, base);
  assert.equal(shown.reason, "Sign in to run the e2e check");
  assert.deepEqual(shown.types, ["email", "password"]);
  await shootPrompt("credentials");
  await inNewPrompt(`(() => {
    if (document.querySelectorAll('input').length !== 2) return null;
    const [email, password] = document.querySelectorAll('input');
    email.value = 'person@example.com';
    password.value = ${JSON.stringify(SECRET)};
    setTimeout(() => document.getElementById('ok').click(), 0);
    return true;
  })()`);
  const result = await pending;
  assert.equal(result.isError, false, result.text);
  assert.match(result.text, /the user filled 2 fields/);
  assert.ok(!result.text.includes(SECRET));
  const values = await evaluateIn((url) => url.startsWith(`${base}/login`), "[email.value, pw.value]");
  assert.deepEqual(values, ["person@example.com", SECRET]);
  const after = await ok("browser_snapshot", { tab_id: tab });
  assert.ok(!after.includes(SECRET), "the filled password is not in a snapshot");
});

check("closing the sign-in window reports a cancel and fills nothing", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: tab });
  const email = Number(/\[(\d+)\] input\[email\]/.exec(snapshot)[1]);
  const pending = tool("browser_request_credentials", { tab_id: tab, fields: [{ index: email }] });
  await inNewPrompt(`(() => {
    if (!document.querySelector('input')) return null;
    // Cancelling closes this window. Click after the reply is on its way, or
    // the window can close first and the evaluation never answers.
    setTimeout(() => document.getElementById('cancel').click(), 0);
    return true;
  })()`);
  const result = await pending;
  assert.match(result.text, /cancelled/);
});

check("typing into the page itself closes the sign-in window and says not to ask again", async () => {
  await evaluateIn((url) => url.startsWith(`${base}/login`), "(email.value = '', true)");
  const snapshot = await ok("browser_snapshot", { tab_id: tab });
  const email = Number(/\[(\d+)\] input\[email\]/.exec(snapshot)[1]);
  const pending = tool("browser_request_credentials", { tab_id: tab, fields: [{ index: email }] });
  await evaluateInLive(isPrompt, "document.querySelector('input') ? true : null");
  // The person ignores the window and types into the site.
  await evaluateIn((url) => url.startsWith(`${base}/login`), "(email.value = 'typed@example.com', email.dispatchEvent(new Event('input', { bubbles: true })), true)");
  const result = await pending;
  assert.equal(result.isError, false, result.text);
  assert.match(result.text, /filled the fields on the page/);
  assert.match(result.text, /Do not ask again/);
  assert.ok(!result.text.includes("typed@example.com"));
});

check("a blocked site is refused", async () => {
  fs.writeFileSync(policyPath, JSON.stringify({ sites: { localhost: "block" } }));
  const result = await tool("browser_navigate", { tab_id: tab, url: `${otherBase}/article` });
  assert.equal(result.isError, true);
  assert.match(result.text, /blocked by the user's Computer Use policy/);
});

check("the tab's current page is checked too, not only where it navigates", async () => {
  fs.writeFileSync(policyPath, JSON.stringify({ sites: { "127.0.0.1": "block" } }));
  const result = await tool("browser_snapshot", { tab_id: tab });
  assert.equal(result.isError, true);
  assert.match(result.text, /blocked/);
});

check("an ask rule shows an approval prompt, once", async () => {
  fs.writeFileSync(policyPath, JSON.stringify({ sites: { localhost: "ask" } }));
  const pending = tool("browser_navigate", { tab_id: tab, url: `${otherBase}/next` });
  const approvalShown = `document.getElementById('title')?.textContent.startsWith('Let') ? true : null`;
  await evaluateInLive(isPrompt, approvalShown);
  await shootPrompt("approve-site");
  const title = await inNewPrompt(`(() => {
    const title = document.getElementById('title')?.textContent ?? '';
    if (!title.startsWith('Let')) return null;
    setTimeout(() => document.getElementById('ok').click(), 0);
    return title;
  })()`);
  assert.match(title, /Let the agent open localhost/);
  const result = await pending;
  assert.equal(result.isError, false, result.text);
  const again = await tool("browser_snapshot", { tab_id: tab });
  assert.equal(again.isError, false, "no second prompt for the same origin");
});

check("an invalid policy file blocks instead of being ignored", async () => {
  fs.writeFileSync(policyPath, "{ not json");
  const result = await tool("browser_snapshot", { tab_id: tab });
  assert.equal(result.isError, true);
  assert.match(result.text, /policy file .* is invalid/);
  fs.rmSync(policyPath);
});

check("snapshot scopes appended modal controls and indexed actions reach them", async () => {
  await ok("browser_navigate", { tab_id: tab, url: `${base}/next`, return_state: true });
  const background = Array.from({ length: 260 }, (_, i) => `<button>Background ${i}</button>`).join("");
  const html = `<main aria-hidden="true">${background}</main><div role="dialog" aria-modal="true" style="position:fixed;inset:0;background:white"><input aria-label="Domain"><button id="modal-next">Next</button><button>Verify</button></div>`;
  await evaluateIn((url) => url === `${base}/next`, `document.body.innerHTML = ${JSON.stringify(html)}; document.getElementById('modal-next').onclick = () => document.title = 'Modal target clicked'; true`);
  const state = await ok("browser_snapshot", { tab_id: tab });
  assert.match(state, /scope: modal; offset=0, limit=250, total=3/);
  assert.match(state, /\[0\] input "Domain"/);
  assert.match(state, /\[1\] button "Next"/);
  assert.match(state, /\[2\] button "Verify"/);
  assert.doesNotMatch(state, /Background/);
  const after = await ok("browser_click", { tab_id: tab, index: 1, return_state: true });
  assert.match(after, /Modal target clicked/);
  assert.match(after, /scope: modal/);
});

check("a snapshot query searches past the first page and its indices can be clicked", async () => {
  const html = Array.from({ length: 700 }, (_, i) => `<button onclick="document.title = 'Clicked ${i}'">Control ${i}</button>`).join("");
  await evaluateIn((url) => url === `${base}/next`, `document.body.innerHTML = ${JSON.stringify(html)}; true`);
  const found = await ok("browser_snapshot", { tab_id: tab, query: "control 69" });
  assert.match(found, /11 of 700 elements match "control 69"/);
  assert.match(found, /\[69\] button "Control 69"/);
  assert.match(found, /\[699\] button "Control 699"/);
  assert.match(await ok("browser_click", { tab_id: tab, index: 698, return_state: true }), /Clicked 698/);
});

check("snapshot pagination reaches all controls with stable global indices", async () => {
  const html = Array.from({ length: 270 }, (_, i) => `<button>Control ${i}</button>`).join("");
  await evaluateIn((url) => url === `${base}/next`, `document.body.innerHTML = ${JSON.stringify(html)}; document.querySelectorAll('button')[250].onclick = () => document.title = 'Page two clicked'; true`);
  const first = await ok("browser_snapshot", { tab_id: tab });
  assert.match(first, /scope: page; offset=0, limit=250, total=270/);
  assert.match(first, /truncated — continue with browser_snapshot offset=250, limit=250/);
  assert.doesNotMatch(first, /\[250\] button/);
  const second = await ok("browser_snapshot", { tab_id: tab, offset: 250, limit: 20 });
  assert.match(second, /scope: page; offset=250, limit=20, total=270/);
  assert.match(second, /\[250\] button "Control 250"/);
  assert.match(second, /\[269\] button "Control 269"/);
  assert.doesNotMatch(second, /truncated/);
  const after = await ok("browser_click", { tab_id: tab, index: 250, return_state: true });
  assert.match(after, /Page two clicked/);
  for (const options of [{ offset: -1 }, { limit: 251 }]) {
    const result = await tool("browser_snapshot", { tab_id: tab, ...options });
    assert.equal(result.isError, true);
    assert.match(result.text, /offset must|limit must/);
  }
});

let pressTab;
const atPress = (url) => url === `${base}/press`;
check("a background-tab click is real mouse input with a real press's button state (#42)", async () => {
  pressTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/press` }))[1]);
  await ok("browser_select_tab", { tab_id: tab });
  const snapshot = await ok("browser_snapshot", { tab_id: pressTab });
  const index = Number(/\[(\d+)\] button "More message options"/.exec(snapshot)[1]);
  const text = await ok("browser_click", { tab_id: pressTab, index, return_state: true, wait_for_selector: "[role=menuitem]", wait_timeout_ms: 3000 });
  assert.ok(text.startsWith(`clicked in tab ${pressTab} — [${index}] button "More message options", with real mouse input`), text);
  assert.match(text, /readiness: met/);
  assert.deepEqual(await evaluateIn(atPress, "presses"), [
    ["pointerdown", true, 1, "mouse"],
    ["mousedown", true, 1, 1],
    ["mouseup", true, 0, 1],
    ["click", true, 1, "mouse"],
  ]);
});

check("real input survives a cross-site navigation in the same background tab", async () => {
  // 127.0.0.1 → localhost is another site, so Chrome swaps the renderer.
  await ok("browser_navigate", { tab_id: pressTab, url: `${otherBase}/press`, return_state: true });
  const snapshot = await ok("browser_snapshot", { tab_id: pressTab });
  const index = Number(/\[(\d+)\] button "More message options"/.exec(snapshot)[1]);
  const text = await ok("browser_click", { tab_id: pressTab, index, return_state: true, wait_for_selector: "[role=menuitem]", wait_timeout_ms: 3000 });
  assert.ok(text.includes("with real mouse input"), text);
  assert.deepEqual(await evaluateIn((url) => url === `${otherBase}/press`, "presses.map((press) => press[1])"), [true, true, true, true]);
});

// ── editing in a background tab while the user works in another window ──

let editTab;
let userTarget;
const atEditor = (url) => url === `${base}/editor`;
const indexOf = (snapshot, pattern) => {
  const match = new RegExp(`\\[(\\d+)\\] ${pattern}`).exec(snapshot);
  if (!match) throw new Error(`no ${pattern} in:\n${snapshot}`);
  return Number(match[1]);
};
/** The frontmost macOS app, to prove nothing brought Chrome forward. */
const frontApp = () => {
  if (os.platform() !== "darwin") return null;
  try {
    return execFileSync("lsappinfo", ["info", "-only", "name", execFileSync("lsappinfo", ["front"], { encoding: "utf8" }).trim()], { encoding: "utf8" }).trim();
  } catch {
    return null;
  }
};
/** Whether the tab list marks this tab as the active one of its window. */
const tabActive = async (id) => new RegExp(`^\\* tab_id=${id}\\b`, "m").test(await ok("browser_list_tabs", { all: true }));
/**
 * Chrome's own record of window focus, read in the extension's service
 * worker. Unlike document.hasFocus() in the user's page, it does not depend on
 * what else is on screen: another app covering this Chrome hides its pages.
 */
const atWorker = (url) => url === `chrome-extension://${built.extensionId}/background.js`;
const inWorker = (expression) => evaluateIn(atWorker, expression);
let before;

check("an agent tab opens in the background while the user's own window has focus", async () => {
  editTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/editor` }))[1]);
  userTarget = await browserCommand("Target.createTarget", { url: `${base}/user`, newWindow: true });
  await sleep(800);
  before = {
    front: frontApp(),
    ...(await inWorker(`(async () => {
      globalThis.__e2eFocus = [];
      chrome.windows.onFocusChanged.addListener((id) => __e2eFocus.push(id));
      const user = (await chrome.tabs.query({ url: ${JSON.stringify(`${base}/user`)} }))[0];
      return { agentWindow: (await chrome.tabs.get(${editTab})).windowId, userWindow: user.windowId,
        lastFocused: (await chrome.windows.getLastFocused()).id };
    })()`)),
  };
  assert.notEqual(before.agentWindow, before.userWindow, "the user's page is in a window of its own");
  assert.equal(before.lastFocused, before.userWindow, "the user's window has focus");
  assert.equal(await tabActive(editTab), false, "the agent tab is not the active tab");
});

check("a click in the background tab is trusted: a button that ignores synthetic clicks opens its dialog", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  const edit = indexOf(snapshot, 'button "Edit"');
  const text = await ok("browser_click", {
    tab_id: editTab, index: edit, return_state: true, wait_for_selector: "#dialog button", wait_timeout_ms: 3000,
  });
  assert.ok(text.includes("with real mouse input"), text);
  assert.match(text, /readiness: met/);
  assert.match(text, /button "Save"/);
  await evaluateIn(atEditor, "document.getElementById('dialog').hidden = true; true");
});

check("select all with a modifier, then type, replaces an input's value", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  await ok("browser_click", { tab_id: editTab, index: indexOf(snapshot, 'input "Name"') });
  const selected = await ok("browser_press_key", { tab_id: editTab, key: "a", modifiers: ["cmd"] });
  assert.match(selected, /focus is now on \[\d+\] input "Name" with 8 characters selected/, selected);
  await ok("browser_type", { tab_id: editTab, text: "New name" });
  assert.equal(await evaluateIn(atEditor, "document.getElementById('name').value"), "New name");
});

check("ctrl and cmd select all alike, in the platform's own way", async () => {
  const text = await ok("browser_press_key", { tab_id: editTab, key: "a", modifiers: ["ctrl"] });
  assert.match(text, /with 8 characters selected/, text);
  if (os.platform() === "darwin") assert.match(text, /sent Ctrl\+A as Cmd\+A/, text);
});

check("Home, shift+End and Delete edit within the field", async () => {
  await ok("browser_press_key", { tab_id: editTab, key: "Home" });
  await ok("browser_type", { tab_id: editTab, text: ">" });
  assert.equal(await evaluateIn(atEditor, "document.getElementById('name').value"), ">New name");
  await ok("browser_press_key", { tab_id: editTab, key: "ArrowLeft" });
  const selected = await ok("browser_press_key", { tab_id: editTab, key: "End", modifiers: ["shift"] });
  assert.match(selected, /with 9 characters selected/, selected);
  await ok("browser_press_key", { tab_id: editTab, key: "Delete" });
  assert.equal(await evaluateIn(atEditor, "document.getElementById('name').value"), "");
});

check("browser_fill replaces a long multi-line textarea in one call", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  const next = Array.from({ length: 35 }, (_, i) => `New line ${i}, with "quotes" and émoji 🙂.`).join("\n");
  const text = await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'textarea "About"'), text: next });
  assert.match(text, /^filled \[\d+\] textarea "About" in tab \d+ with \d+ characters, replacing its value$/, text);
  assert.equal(await evaluateIn(atEditor, "document.getElementById('about').value"), next);
});

check("browser_fill replaces contenteditable text and fields inside a shadow root", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  // #72: editable-in-place text says so.
  await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'div\\[editable\\] "Rich"'), text: "Plain new text" });
  await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'input "Shadow input"'), text: "shadow new" });
  await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'div\\[editable\\] "Shadow rich"'), text: "shadow rich new" });
  assert.deepEqual(await evaluateIn(atEditor, `(() => {
    const root = document.querySelector('x-field').shadowRoot;
    return [document.getElementById('rich').innerText, root.getElementById('inner').value, root.getElementById('innerRich').innerText];
  })()`), ["Plain new text", "shadow new", "shadow rich new"]);
});

check("browser_fill with an empty string clears the field", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  const text = await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'input "Shadow input"'), text: "" });
  assert.match(text, /^cleared \[\d+\] input "Shadow input"/, text);
  assert.equal(await evaluateIn(atEditor, "document.querySelector('x-field').shadowRoot.getElementById('inner').value"), "");
});

check("browser_fill says what the field holds when the page limits or refuses the text", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  const limited = await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'input "Code"'), text: "ABCDEFG" });
  assert.match(limited, /but the field now holds 4 characters that differ from the text: "ABCD"/, limited);
  // A page that cancels the input decided; the extension does not force it.
  const refused = await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'input "Locked"'), text: "changed" });
  assert.match(refused, /holds 4 characters that differ from the text: "keep"/, refused);
  assert.doesNotMatch(refused, /set its value directly/);
  assert.equal(await evaluateIn(atEditor, "document.getElementById('locked').value"), "keep");
});

check("the user keeps typing in their own window while the agent types in its tab", async () => {
  const user = (await (await fetch(`http://127.0.0.1:${devtoolsPort}/json`)).json()).find((t) => t.type === "page" && t.url === `${base}/user`);
  const socket = new WebSocket(user.webSocketDebuggerUrl);
  await new Promise((resolve) => socket.addEventListener("open", resolve, { once: true }));
  let next = 0;
  const send = (method, params) => new Promise((resolve) => {
    const id = ++next;
    socket.addEventListener("message", function answer(event) {
      if (JSON.parse(event.data).id === id) { socket.removeEventListener("message", answer); resolve(); }
    });
    socket.send(JSON.stringify({ id, method, params }));
  });
  await send("Runtime.evaluate", { expression: "document.getElementById('mine').focus()" });
  const mine = "the user's own words, typed one key at a time";
  const typing = (async () => {
    for (const char of mine) {
      await send("Input.dispatchKeyEvent", { type: "keyDown", key: char, text: char });
      await send("Input.dispatchKeyEvent", { type: "keyUp", key: char });
      await sleep(15);
    }
  })();
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  const agent = Array.from({ length: 20 }, (_, i) => `agent line ${i}`).join("\n");
  await ok("browser_fill", { tab_id: editTab, index: indexOf(snapshot, 'textarea "About"'), text: agent });
  await ok("browser_press_key", { tab_id: editTab, key: "End", modifiers: ["cmd"] });
  await ok("browser_type", { tab_id: editTab, text: " and more" });
  await typing;
  socket.close();
  assert.equal(await evaluateIn(atEditor, "document.getElementById('about').value"), agent + " and more");
  assert.equal(await evaluateIn((url) => url === `${base}/user`, "document.getElementById('mine').value"), mine);
});

check("every edit reached the page as trusted input events", async () => {
  const events = await evaluateIn(atEditor, "events");
  assert.ok(events.length >= 10, `only ${events.length} input events`);
  assert.deepEqual(events.filter(([, trusted]) => !trusted), [], "an untrusted input event");
});

check("a browser shortcut stays in the page: cmd+w does not close the tab", async () => {
  await ok("browser_press_key", { tab_id: editTab, key: "w", modifiers: ["cmd"] });
  await ok("browser_press_key", { tab_id: editTab, key: "w", modifiers: ["ctrl"] });
  await sleep(300);
  assert.match(await ok("browser_list_tabs"), new RegExp(`tab_id=${editTab}\\b`));
});

check("snapshot lists table, grid and custom-element rows, and a row click is trusted", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: editTab });
  assert.match(snapshot, /\] row "Cara \| Owner"/);
  assert.match(snapshot, /\] row "Name \| Role"/);
  assert.match(snapshot, /\] row "Ben \| Viewer"/);
  assert.doesNotMatch(snapshot, /cell "Ben"/, "grid cells that are not click targets stay out");
  const ana = indexOf(snapshot, 'x-row\\[clickable\\] "Ana Admin"');
  const text = await ok("browser_click", { tab_id: editTab, index: ana });
  assert.ok(text.includes("with real mouse input"), text);
  assert.deepEqual(await evaluateIn(atEditor, "rowClicks"), [true]);
});

check("none of it selected the agent tab, raised Chrome or took focus from the user's window", async () => {
  assert.equal(await tabActive(editTab), false, "the agent tab became the active tab");
  const after = await inWorker(`(async () => ({ focus: __e2eFocus, lastFocused: (await chrome.windows.getLastFocused()).id }))()`);
  assert.ok(!after.focus.includes(before.agentWindow), `the agent's window took focus (${JSON.stringify(after.focus)})`);
  assert.equal(after.lastFocused, before.userWindow, "focus left the user's window");
  // The person at this computer may switch apps during the run; what must not
  // happen is this Chrome coming forward when it was not in front.
  const front = frontApp();
  if (before.front !== null && !/Chrome for Testing|Chromium/.test(before.front)) {
    assert.doesNotMatch(front ?? "", /Chrome for Testing|Chromium/, "the test Chrome came to the front");
  }
  await browserCommand("Target.closeTarget", { targetId: userTarget.targetId });
  await ok("browser_close_tab", { tab_id: editTab });
});

// ── checkboxes: real labels, state, and no press on whatever is in front ──

let permsTab;
const atPerms = (url) => url === `${base}/perms`;
const checkedBoxes = () => evaluateIn(atPerms, "[...document.querySelectorAll('input[type=checkbox]')].filter((box) => box.checked).map((box) => box.id)");

check("checkboxes are listed by their label with their state, never as \"on\"", async () => {
  permsTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/perms` }))[1]);
  await sleep(500);
  const snapshot = await ok("browser_snapshot", { tab_id: permsTab });
  assert.match(snapshot, /\] input\[checkbox\] "Admin \(all permissions\)" \(unchecked\)/);
  assert.match(snapshot, /\] input\[checkbox\] "Permission 29" \(unchecked\)  \(scrolled out of view\)/);
  assert.match(snapshot, /\] input\[checkbox\] "Labelled and locked" \(checked, disabled\)/);
  assert.match(snapshot, /\] div "Aria named" \(checked\)/);
  assert.doesNotMatch(snapshot, /"on"/);
  assert.doesNotMatch(snapshot, /div\[clickable\] "Permission/, "a checkbox's wrapper is not listed beside it");
  // Indices hold from one snapshot to the next of an unchanged page.
  assert.equal(await ok("browser_snapshot", { tab_id: permsTab }), snapshot);
});

check("an out-of-view checkbox is scrolled into view, pressed, and reports its new state; Admin is untouched", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: permsTab });
  const index = indexOf(snapshot, 'input\\[checkbox\\] "Permission 12"');
  const text = await ok("browser_click", { tab_id: permsTab, index });
  assert.ok(text.includes(`[${index}] input "Permission 12", with real mouse input — it is now checked`), text);
  assert.deepEqual(await checkedBoxes(), ["p12", "labelled"]);
});

check("a checkbox behind a banner is not clicked, and nothing else is pressed in its place", async () => {
  await evaluateIn(atPerms, "document.getElementById('list').scrollTop = 1e6; true");
  // Pin it under the banner: the list cannot scroll it any higher.
  await evaluateIn(atPerms, "document.getElementById('list').style.height = '2000px'; true");
  const snapshot = await ok("browser_snapshot", { tab_id: permsTab });
  const index = indexOf(snapshot, 'input\\[checkbox\\] "Permission 29"');
  const result = await tool("browser_click", { tab_id: permsTab, index });
  assert.equal(result.isError, true, result.text);
  assert.match(result.text, /not clicked: \[\d+\] input "Permission 29" cannot be reached — div "Unsaved changes" covers it/);
  assert.match(result.text, /Nothing was pressed/);
  assert.deepEqual(await checkedBoxes(), ["p12", "labelled"], "no checkbox changed");
  await ok("browser_close_tab", { tab_id: permsTab });
});

// ── attaching files (#67): staged in the input, never submitted ──

let uploadTab;
const atUpload = (url) => url === `${base}/upload`;
const uploadDir = path.join(root, "uploads");
fs.mkdirSync(uploadDir, { recursive: true });
const upload = (name, body) => {
  const file = path.join(uploadDir, name);
  fs.writeFileSync(file, body);
  return file;
};
const cv = upload("cv.txt", "curriculum vitae\n");
const first = upload("first.txt", "one");
const second = upload("second.csv", "a,b\n1,2\n");
const pageChanges = () => evaluateIn(atUpload, "changes");

check("snapshot lists file inputs, ones hidden behind a label or a button too", async () => {
  uploadTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/upload` }))[1]);
  await sleep(500);
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  for (const name of ["Resume", "Attachments", "Choose photo", "Document"]) {
    indexOf(snapshot, `input\\[file\\] "${name}"`);
  }
  indexOf(snapshot, 'label\\[clickable\\] "Choose photo"');
});

check("browser_upload_file stages one file; the page's change handler sees it and nothing is submitted", async () => {
  const wasActive = await tabActive(uploadTab);
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const text = await ok("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Resume"'), paths: [cv] });
  assert.match(text, /^attached 1 file to \[\d+\] input\[file\] "Resume" in tab \d+: cv\.txt — the page got its change event\. No form was submitted/, text);
  assert.match(text, /may already be sending them, so check the page before attaching again/);
  assert.doesNotMatch(text, /has not received/);
  assert.equal(await evaluateIn(atUpload, "document.getElementById('status').textContent"), "one: cv.txt (17 bytes)");
  assert.deepEqual(await pageChanges(), [["input", "one", true], ["change", "one", true, ["cv.txt"]]]);
  assert.deepEqual(await evaluateIn(atUpload, "[window.submitted, location.pathname]"), [false, "/upload"]);
  assert.equal(await tabActive(uploadTab), wasActive, "uploading changed which tab is active");
});

check("browser_upload_file stages several files on a multiple input and return_state shows them", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const text = await ok("browser_upload_file", {
    tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Attachments"'), paths: [first, second], return_state: true,
  });
  assert.match(text, /^attached 2 files to \[\d+\] input\[file\] "Attachments" in tab \d+: first\.txt, second\.csv — the page got its change event/, text);
  assert.match(text, /page after the action/);
  assert.match(text, /input\[file\] "Attachments" \(2 files\)/);
  assert.deepEqual(await evaluateIn(atUpload, "[...document.getElementById('many').files].map((file) => [file.name, file.size])"),
    [["first.txt", 3], ["second.csv", 8]]);
});

check("several files for an input without multiple are refused and the input keeps its file", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const before = (await pageChanges()).length;
  const result = await tool("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Resume"'), paths: [first, second] });
  assert.equal(result.isError, true, result.text);
  assert.match(result.text, /not attached: \[\d+\] input\[file\] "Resume" takes one file \(it has no multiple attribute\) and 2 were given/);
  assert.deepEqual(await evaluateIn(atUpload, "[...document.getElementById('one').files].map((file) => file.name)"), ["cv.txt"]);
  assert.equal((await pageChanges()).length, before, "the page got events for a refused upload");
});

check("a label for a hidden file input, and the hidden input itself, take files", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const viaLabel = await ok("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'label\\[clickable\\] "Choose photo"'), paths: [first] });
  assert.match(viaLabel, /^attached 1 file to the file input of \[\d+\] label "Choose photo" in tab \d+: first\.txt/, viaLabel);
  const direct = await ok("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Document"'), paths: [second] });
  assert.match(direct, /^attached 1 file to \[\d+\] input\[file\] "Document" in tab \d+: second\.csv/, direct);
  const changes = await pageChanges();
  assert.deepEqual(changes.slice(-4), [
    ["input", "photo", true], ["change", "photo", true, ["first.txt"]],
    ["input", "doc", true], ["change", "doc", true, ["second.csv"]],
  ]);
});

check("a page that uploads in its change handler and empties the input is told apart from a failed attach (#89)", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const text = await ok("browser_upload_file", {
    tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Paste, drop, or click to add files"'), paths: [first, second],
  });
  assert.match(text, /^attached 2 files to \[\d+\] input\[file\] "Paste, drop, or click to add files" in tab \d+: first\.txt, second\.csv — the page took them in its change event and then emptied the input/, text);
  assert.doesNotMatch(text, /were sent|has not received/);
  assert.match(text, /Do not attach them again/);
  assert.deepEqual(await evaluateIn(atUpload, "[document.getElementById('drop').files.length, window.uploaded]"), [0, ["first.txt", "second.csv"]]);
  const swapSnapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const swapped = await ok("browser_upload_file", {
    tab_id: uploadTab, index: indexOf(swapSnapshot, 'input\\[file\\] "Add images"'), paths: [cv],
  });
  assert.match(swapped, /^attached 1 file to \[\d+\] input\[file\] "Add images" in tab \d+: cv\.txt — the page took them in its change event and then replaced the input with a new one/, swapped);
  assert.deepEqual(await evaluateIn(atUpload, "[window.uploaded, window.submitted]"), [["first.txt", "second.csv", "cv.txt"], false]);
});

check("a missing file is refused before anything reaches the page", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const before = (await pageChanges()).length;
  const missing = path.join(uploadDir, "not-there.pdf");
  const result = await tool("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Attachments"'), paths: [first, missing] });
  assert.equal(result.isError, true, result.text);
  assert.match(result.text, /not attached: .*not-there\.pdf does not exist on this computer/);
  assert.match(result.text, /nothing was sent to the page/);
  const folder = await tool("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Resume"'), paths: [uploadDir] });
  assert.match(folder.text, /is a folder, not a file/);
  assert.equal((await pageChanges()).length, before);
  assert.deepEqual(await evaluateIn(atUpload, "document.getElementById('many').files.length"), 2);
});

check("an element that is not a file input is refused, the button that opens one included", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const result = await tool("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'button "Add document"'), paths: [cv] });
  assert.equal(result.isError, true, result.text);
  assert.match(result.text, /not attached: element \d+ is button, not a file input or a label for one/);
  const send = await tool("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'button "Send"'), paths: [cv] });
  assert.match(send.text, /is button, not a file input/);
  assert.deepEqual(await evaluateIn(atUpload, "[window.submitted, location.pathname]"), [false, "/upload"]);
});

check("a stale index is refused, not sent to whatever took its place", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const index = indexOf(snapshot, 'input\\[file\\] "Resume"');
  // The page re-renders the input, as frameworks do: the old index is gone.
  // (A clone would carry the old input's files, so build a new one.)
  await evaluateIn(atUpload, `(() => {
    const fresh = Object.assign(document.createElement('input'), { type: 'file', id: 'one', name: 'resume' });
    document.getElementById('one').replaceWith(fresh);
    return true;
  })()`);
  const result = await tool("browser_upload_file", { tab_id: uploadTab, index, paths: [cv] });
  assert.equal(result.isError, true, result.text);
  assert.match(result.text, new RegExp(`element ${index} is no longer on the page — call browser_snapshot again`));
  assert.equal(await evaluateIn(atUpload, "document.getElementById('one').files.length"), 0);
});

check("another session cannot attach files in this session's tab", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  const result = await tool("browser_upload_file", {
    session_id: "e2e-other", tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Resume"'), paths: [cv],
  });
  assert.equal(result.isError, true, result.text);
  assert.match(result.text, /not one of this agent's tabs/);
  assert.equal(await evaluateIn(atUpload, "document.getElementById('one').files.length"), 0);
});

check("a blocked site gets no files", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: uploadTab });
  fs.writeFileSync(policyPath, JSON.stringify({ sites: { "127.0.0.1": "block" } }));
  try {
    const result = await tool("browser_upload_file", { tab_id: uploadTab, index: indexOf(snapshot, 'input\\[file\\] "Resume"'), paths: [cv] });
    assert.equal(result.isError, true, result.text);
    assert.match(result.text, /blocked by the user's Computer Use policy/);
  } finally {
    fs.rmSync(policyPath, { force: true });
  }
  assert.equal(await evaluateIn(atUpload, "document.getElementById('one').files.length"), 0);
  await ok("browser_close_tab", { tab_id: uploadTab });
});

// ── native selects and hover menus ──

let chooseTab;
const atChoose = (url) => url === `${base}/choose`;

check("browser_select_option chooses by label or value; the page gets input and change; snapshots show the choice", async () => {
  chooseTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/choose` }))[1]);
  await sleep(500);
  const snapshot = await ok("browser_snapshot", { tab_id: chooseTab });
  assert.match(snapshot, /select "Size" \("Medium" selected of 4 options\)/, snapshot);
  const size = indexOf(snapshot, 'select "Size"');
  const text = await ok("browser_select_option", { tab_id: chooseTab, index: size, values: ["large"], return_state: true });
  assert.match(text, /^\[\d+\] select "Size" in tab \d+ now has "Large" selected — the page got its input and change events/, text);
  assert.match(text, /select "Size" \("Large" selected of 4 options\)/, text);
  assert.equal(await evaluateIn(atChoose, "document.getElementById('size').value"), "l");
  assert.deepEqual(await evaluateIn(atChoose, "events"), [["input", "size"], ["change", "size", ["l"]]]);
  const same = await ok("browser_select_option", { tab_id: chooseTab, index: size, values: ["l"] });
  assert.match(same, /it already had that, so the page got no change event/, same);
  assert.equal((await evaluateIn(atChoose, "events")).length, 2, "no events for an unchanged choice");
});

check("a multiple select holds exactly the values given; a missing, disabled or extra choice changes nothing", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: chooseTab });
  const colors = indexOf(snapshot, 'select "Colors"');
  const size = indexOf(snapshot, 'select "Size"');
  const text = await ok("browser_select_option", { tab_id: chooseTab, index: colors, values: ["Blue", "Red"] });
  assert.match(text, /now has "Red", "Blue" selected/, text);
  assert.deepEqual(await evaluateIn(atChoose, "[...document.getElementById('colors').selectedOptions].map((o) => o.value)"), ["Red", "Blue"]);
  const before = (await evaluateIn(atChoose, "events")).length;
  const missing = await tool("browser_select_option", { tab_id: chooseTab, index: size, values: ["Huge"] });
  assert.equal(missing.isError, true, missing.text);
  assert.match(missing.text, /nothing chosen: element \d+ has no option "Huge"\. Its options: "Small" \(value "s"\), "Medium" \(value "m"\)/);
  const disabled = await tool("browser_select_option", { tab_id: chooseTab, index: size, values: ["Extra large"] });
  assert.match(disabled.text, /option "Extra large" of element \d+ is disabled/);
  const two = await tool("browser_select_option", { tab_id: chooseTab, index: size, values: ["s", "m"] });
  assert.match(two.text, /takes one choice/);
  const notSelect = await tool("browser_select_option", { tab_id: chooseTab, index: indexOf(snapshot, 'button "Help"'), values: ["x"] });
  assert.match(notSelect.text, /is button, not a native select/);
  assert.equal(await evaluateIn(atChoose, "document.getElementById('size').value"), "l");
  assert.equal((await evaluateIn(atChoose, "events")).length, before, "refused choices fired no events");
});

check("browser_hover opens hover menus with real pointer movement and presses nothing", async () => {
  const snapshot = await ok("browser_snapshot", { tab_id: chooseTab });
  const help = await ok("browser_hover", {
    tab_id: chooseTab, index: indexOf(snapshot, 'button "Help"'), return_state: true, wait_for_selector: "#tip a", wait_timeout_ms: 3000,
  });
  assert.match(help, /^hovered over \[\d+\] button "Help" in tab \d+ with the real mouse pointer; nothing was pressed/, help);
  assert.match(help, /readiness: met/);
  assert.match(help, /a "Docs"/);
  assert.deepEqual(await evaluateIn(atChoose, "hovers"), [["mouseenter", true]], "a trusted mouseenter, and no press");
  // CSS :hover follows the real pointer too.
  const menu = await ok("browser_hover", {
    tab_id: chooseTab, index: indexOf(snapshot, 'div "Products"'), return_state: true, wait_for_selector: "#sub a", wait_timeout_ms: 3000,
  });
  assert.match(menu, /readiness: met/, menu);
  assert.match(menu, /a "Laptops"/, menu);
  await ok("browser_close_tab", { tab_id: chooseTab });
});

check("a click still lets the page's hover handlers run first, and what follows sees its result", async () => {
  const atHover = (url) => url === `${base}/hoverclick`;
  const hoverTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/hoverclick` }))[1]);
  await sleep(500);
  const snapshot = await ok("browser_snapshot", { tab_id: hoverTab });
  const click = async (name, from = snapshot) => {
    await evaluateIn(atHover, "got.length = 0");
    const text = await ok("browser_click", { tab_id: hoverTab, index: indexOf(from, `button "${name}"`) });
    return { text, got: await evaluateIn(atHover, "got") };
  };
  const last = (clicked) => clicked.got.at(-1)?.[0];
  if (/button "Delete row"/.test(snapshot)) assert.deepEqual((await click("Delete row")).got, [["del", true]]);
  // Moved or covered by its own hover: the press that misses is told from one that landed.
  for (const [name, id] of [["Runaway", "mover"], ["Covered on hover", "victim"]]) {
    const clicked = await click(name);
    assert.match(clicked.text, /as page events \(real input did not reach it\)/, name);
    assert.equal(last(clicked), id, name);
  }
  assert.equal(last(await click("Products")), "menu");
  const opened = await ok("browser_snapshot", { tab_id: hoverTab });
  assert.deepEqual((await click("Laptops", opened)).got, [["item", true]], "the item its hover revealed");
  await ok("browser_click", { tab_id: hoverTab, index: indexOf(opened, 'button "Save"') });
  assert.match(await ok("browser_snapshot", { tab_id: hoverTab }), /button "Saved"/, "a snapshot right after the click is too early");
  const asked = await ok("browser_click", { tab_id: hoverTab, index: indexOf(opened, 'button "Ask"') });
  assert.match(asked, /^clicked in tab \d+ .*Really\?/s, "a dialog the click opened is the click's result");
  await ok("browser_handle_dialog", { tab_id: hoverTab, action: "accept" });
  await ok("browser_close_tab", { tab_id: hoverTab });
});

// Headless Chrome reports every tab hidden, the front one too, so only a
// headed run has a tab real input can reach. browser_select_tab only switches
// when the user is already on an agent tab, so bring it up as a person would.
if (argv.includes("--headed")) check("a click in a shown tab is real mouse input (#42)", async () => {
  await ok("browser_navigate", { tab_id: pressTab, url: `${base}/press` });
  await evaluateIn(atPress, {}, "Page.bringToFront");
  const snapshot = await ok("browser_snapshot", { tab_id: pressTab });
  const index = Number(/\[(\d+)\] button "More message options"/.exec(snapshot)[1]);
  const text = await ok("browser_click", { tab_id: pressTab, index, return_state: true, wait_for_selector: "[role=menuitem]", wait_timeout_ms: 3000 });
  assert.ok(text.startsWith(`clicked in tab ${pressTab} — [${index}] button "More message options", with real mouse input`), text);
  assert.match(text, /readiness: met/);
  assert.deepEqual(await evaluateIn(atPress, "presses"), [
    ["pointerdown", true, 1, "mouse"],
    ["mousedown", true, 1, 1],
    ["mouseup", true, 0, 1],
    ["click", true, 1, "mouse"],
  ]);
  await ok("browser_close_tab", { tab_id: pressTab });
});

// #43: report Chrome active-tab metadata without claiming that the page rendered.
check("browser_select_tab reports active metadata without claiming rendering (#43)", async () => {
  const shown = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/press` }))[1]);
  const first = await ok("browser_select_tab", { tab_id: shown });
  if (first.startsWith(`tab ${shown} was NOT brought to front`)) {
    assert.match(first, /bring_to_front=true/);
    assert.equal(await tabActive(shown), false, "the reply said not shown, the tab list says active");
  } else {
    assert.ok(first.startsWith(`tab ${shown} is reported active by Chrome`), first);
    assert.match(first, /page rendering is not verified/);
    assert.equal(await tabActive(shown), true, "the reply said active, the tab list says inactive");
  }
  const forced = await ok("browser_select_tab", { tab_id: shown, bring_to_front: true });
  assert.ok(forced.startsWith(`tab ${shown} is reported active by Chrome and its window was brought to front; page rendering is not verified`), forced);
  assert.equal(await tabActive(shown), true, "bring_to_front left the tab inactive");
  await ok("browser_close_tab", { tab_id: shown });
});

// #63: a tab whose window is minimized gets no frames, so a page that shows
// itself on its first frame read as empty: no controls and no text.
check("a page hidden until its first frame is listed and read with its window minimized (#63)", async () => {
  const id = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/stencil` }))[1]);
  await sleep(800);
  const { targetInfos } = await browserCommand("Target.getTargets");
  const target = targetInfos.find((info) => info.type === "page" && info.url.endsWith("/stencil"));
  const { windowId } = await browserCommand("Browser.getWindowForTarget", { targetId: target.targetId });
  await browserCommand("Browser.setWindowBounds", { windowId, bounds: { windowState: "minimized" } });
  try {
    await sleep(500);
    const snap = await ok("browser_snapshot", { tab_id: id });
    assert.match(snap, /button "Rename"/);
    assert.doesNotMatch(snap, /not drawing/);
    assert.match(await ok("browser_read", { tab_id: id }), /# Weekly sync\nRename/);
  } finally {
    await browserCommand("Browser.setWindowBounds", { windowId, bounds: { windowState: "normal" } });
    await ok("browser_close_tab", { tab_id: id });
  }
});

// ── JavaScript dialogs (#66) ────────────────────────────────────────────────
// Every dialog here opens in a background tab. Nothing below brings Chrome
// forward or sends OS input: the dialogs are answered through the debugger.

let dialogTab;
const DIALOG = /dialog open: JavaScript (\w+) dialog (d\d+): "([^"]*)"/;
/** Click a button on the dialogs page by its label; the dialog it opens is in the reply. */
async function clickButton(label) {
  const snapshot = await ok("browser_snapshot", { tab_id: dialogTab });
  return ok("browser_click", { tab_id: dialogTab, index: indexOf(snapshot, `button "${label}"`) });
}
/** The dialog the snapshot shows: [type, id, message]. */
async function pendingDialog() {
  const snapshot = await ok("browser_snapshot", { tab_id: dialogTab });
  const match = DIALOG.exec(snapshot);
  if (!match) throw new Error(`no dialog in:\n${snapshot}`);
  return match.slice(1);
}
const pageTitle = async () => (await ok("browser_snapshot", { tab_id: dialogTab })).split("  [")[0];

check("an alert shows in the snapshot, pauses other commands, and is accepted by id", async () => {
  dialogTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/dialogs` }))[1]);
  await sleep(500);
  const clicked = await clickButton("Alert");
  assert.match(clicked, /the page opened a JavaScript alert dialog d\d+: "Saved" and is paused until it is answered/, clicked);
  const [type, id, message] = await pendingDialog();
  assert.deepEqual([type, message], ["alert", "Saved"]);
  // A command that would hang behind the dialog says so at once.
  const started = Date.now();
  const read = await tool("browser_read", { tab_id: dialogTab });
  assert.equal(read.isError, true);
  assert.match(read.text, new RegExp(`not started: tab ${dialogTab} is showing a JavaScript alert dialog ${id}: "Saved"`));
  assert.ok(Date.now() - started < 3000, "it waited on the paused page");
  const answered = await ok("browser_handle_dialog", { tab_id: dialogTab, action: "accept", dialog_id: id });
  assert.match(answered, new RegExp(`^accepted the dialog in tab ${dialogTab} — JavaScript alert dialog ${id}: "Saved"`), answered);
  assert.equal(await pageTitle(), "after alert", "the page carried on after the alert");
});

check("a confirm can be accepted or dismissed, and the page sees which", async () => {
  await clickButton("Confirm");
  let [type, id] = await pendingDialog();
  assert.equal(type, "confirm");
  await ok("browser_handle_dialog", { tab_id: dialogTab, action: "accept", dialog_id: id });
  assert.equal(await pageTitle(), "confirm true");
  await clickButton("Confirm");
  [, id] = await pendingDialog();
  await ok("browser_handle_dialog", { tab_id: dialogTab, action: "dismiss", dialog_id: id });
  assert.equal(await pageTitle(), "confirm false");
});

check("a prompt takes the agent's text, or keeps its default text", async () => {
  await clickButton("Prompt");
  let [type, id] = await pendingDialog();
  assert.equal(type, "prompt");
  assert.match(await ok("browser_snapshot", { tab_id: dialogTab }), /\(default text "Groceries"\)/);
  const typed = await ok("browser_handle_dialog", { tab_id: dialogTab, action: "accept", dialog_id: id, prompt_text: "Hardware" });
  assert.match(typed, /entering 8 characters/);
  assert.equal(await pageTitle(), "prompt Hardware");
  await clickButton("Prompt");
  [, id] = await pendingDialog();
  assert.match(await ok("browser_handle_dialog", { tab_id: dialogTab, action: "accept", dialog_id: id }), /keeping its default text/);
  assert.equal(await pageTitle(), "prompt Groceries");
});

check("with no dialog open, handle_dialog answers nothing and says so", async () => {
  const result = await tool("browser_handle_dialog", { tab_id: dialogTab, action: "accept" });
  assert.equal(result.isError, true);
  assert.match(result.text, /has no JavaScript dialog open, so nothing was answered/);
});

check("a dialog that replaced the one the agent read is refused, not answered", async () => {
  await clickButton("Chain");
  const [, first] = await pendingDialog();
  const answered = await ok("browser_handle_dialog", { tab_id: dialogTab, action: "accept", dialog_id: first });
  // The page opened its alert as soon as the confirm closed.
  const next = /The page opened another at once: JavaScript alert dialog (d\d+): "Then this one"/.exec(answered);
  assert.ok(next, answered);
  const stale = await tool("browser_handle_dialog", { tab_id: dialogTab, action: "dismiss", dialog_id: first });
  assert.equal(stale.isError, true);
  assert.match(stale.text, new RegExp(`dialog ${first} is no longer open; tab ${dialogTab} now shows JavaScript alert dialog ${next[1]}: "Then this one". Nothing was answered`));
  assert.deepEqual((await pendingDialog()).slice(1), [next[1], "Then this one"], "the replacement is still open");
  await ok("browser_handle_dialog", { tab_id: dialogTab, action: "accept", dialog_id: next[1] });
  assert.equal(await pageTitle(), "chain true");
});

check("another session cannot answer the dialog or read the tab's problems", async () => {
  await clickButton("Confirm");
  const [, id] = await pendingDialog();
  for (const name of ["browser_handle_dialog", "browser_page_errors"]) {
    const result = await tool(name, { session_id: "e2e-intruder", tab_id: dialogTab, action: "accept", dialog_id: id });
    assert.equal(result.isError, true, name);
    assert.match(result.text, /not one of this agent's tabs/, name);
  }
  assert.equal((await pendingDialog())[1], id, "the dialog is still open");
  await ok("browser_handle_dialog", { tab_id: dialogTab, action: "dismiss", dialog_id: id });
  assert.equal(await pageTitle(), "confirm false");
  assert.equal(await tabActive(dialogTab), false, "the tab was brought to front");
  await ok("browser_close_tab", { tab_id: dialogTab });
});

// ── page problems (#65) ─────────────────────────────────────────────────────

check("browser_page_errors reports an exception, a console error and failed requests, redacted", async () => {
  const id = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/clean` }))[1]);
  await sleep(500);
  // Attach first, so the broken page loads while the agent watches for failed
  // requests. Its exception and console error come from what Chrome kept.
  await ok("browser_snapshot", { tab_id: id });
  await ok("browser_navigate", { tab_id: id, url: `${base}/broken`, return_state: true });
  await sleep(500);
  const text = await ok("browser_page_errors", { tab_id: id });
  assert.match(text, new RegExp(`^\\d+ problems in tab ${id}: exceptions and console errors the page has logged since it loaded \\(Chrome keeps a limited number\\), and failed requests since the agent attached \\d+s ago`), text);
  assert.match(text, /exception \d+s ago: Uncaught TypeError: Cannot read properties of null \(reading 'boom'\)/, text);
  assert.match(text, /console\.error \d+s ago: render failed/, text);
  assert.match(text, new RegExp(`request \\d+s ago: HTTP 404 Not Found  \\[${base}/missing\\.png\\]`), text);
  assert.match(text, new RegExp(`request \\d+s ago: HTTP 500 Internal Server Error  \\[${base}/api/fail\\]`), text);
  assert.doesNotMatch(text, /SECRET-IN-QUERY|#frag/, "a query value or fragment reached the model");
  // Reading them did not reload, navigate or show the tab.
  assert.match(await ok("browser_snapshot", { tab_id: id }), new RegExp(`^Broken {2}\\[${base}/broken\\]`));
  assert.equal(await tabActive(id), false, "the tab was brought to front");
  const ages = (reply) => reply.replace(/\d+s ago/g, "_ ago");
  assert.equal(ages(await ok("browser_page_errors", { tab_id: id })), ages(text), "reading them changed what is there");
  await ok("browser_close_tab", { tab_id: id });
});

check("a clean page gives a clear empty result", async () => {
  const id = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/clean` }))[1]);
  await sleep(500);
  await ok("browser_snapshot", { tab_id: id });
  await ok("browser_navigate", { tab_id: id, url: `${base}/clean`, return_state: true });
  const text = await ok("browser_page_errors", { tab_id: id });
  assert.match(text, new RegExp(`^no problems in tab ${id}: no uncaught exceptions or console errors logged since the page loaded, and no failed requests since the agent attached \\d+s ago$`), text);
  await ok("browser_close_tab", { tab_id: id });
});

// The best-known CDP check: log an Error whose stack getter runs only when a
// debugger with Runtime enabled serializes console arguments. Runtime is on
// only while browser_page_errors reads Chrome's record, never in between.
check("the page cannot see Runtime enabled while the agent works in it", async () => {
  const id = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/probe` }))[1]);
  await sleep(500);
  const atProbe = (url) => url === `${base}/probe`;
  await ok("browser_snapshot", { tab_id: id });
  await ok("browser_click", { tab_id: id, index: indexOf(await ok("browser_snapshot", { tab_id: id }), 'button "Go"') });
  await sleep(600);
  assert.equal(await evaluateIn(atProbe, "window.probed"), 0, "the probe saw Runtime enabled while the agent acted");
  await ok("browser_page_errors", { tab_id: id });
  const during = await evaluateIn(atProbe, "window.probed");
  await sleep(600);
  assert.equal(await evaluateIn(atProbe, "window.probed"), during, "Runtime stayed on after browser_page_errors");
  console.log(`     (the probe fired ${during} times during browser_page_errors' replay)`);
  await ok("browser_close_tab", { tab_id: id });
});

let failed = 0;
check("frames in a background tab: read, click, fill, wait and see them while the user keeps their tab", async () => {
  // The user's own tab is the active one in the window the agent's tab opens in.
  const userTab = await inWorker(`(async () => {
    const win = (await chrome.windows.getLastFocused({ windowTypes: ["normal"] })).id;
    const tab = await chrome.tabs.create({ windowId: win, url: ${JSON.stringify(`${base}/user`)}, active: true });
    return tab.id;
  })()`);
  const supportTab = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/support` }))[1]);
  await sleep(1200);
  const state = () => inWorker(`(async () => {
    const tab = await chrome.tabs.get(${supportTab});
    const [active] = await chrome.tabs.query({ active: true, windowId: tab.windowId });
    return { sameWindow: (await chrome.tabs.get(${userTab})).windowId === tab.windowId, agentActive: tab.active, activeId: active?.id };
  })()`);
  const start = await state();
  const front = frontApp();
  // Chrome's own record of window focus, from here on.
  await inWorker(`(() => {
    globalThis.__framesFocus = [];
    chrome.windows.onFocusChanged.addListener((id) => __framesFocus.push(id));
    return true;
  })()`);
  assert.equal(start.sameWindow, true, "the agent's tab opened in the user's window");
  assert.equal(start.agentActive, false);
  assert.equal(start.activeId, userTab, "the user's tab is not the active one");

  const snapshot = await ok("browser_snapshot", { tab_id: supportTab });
  assert.match(snapshot, /\] button "Top button"/);
  assert.match(snapshot, /button "Open FAQ" \(in frame "FAQ"\)/);
  const message = indexOf(snapshot, 'textarea "Message" \\(in frame "Support Widget"\\)');
  const send = indexOf(snapshot, 'button "Send" \\(in frame "Support Widget"\\)');
  assert.doesNotMatch(snapshot, /not searched/);

  const read = await ok("browser_read", { tab_id: supportTab });
  assert.match(read, /\[frame "Support Widget"\]\nHello from the assistant\. How can I help\?/);

  const filled = await ok("browser_fill", { tab_id: supportTab, index: message, text: "Where is my payout?" });
  assert.match(filled, /in frame "Support Widget"/);
  assert.doesNotMatch(filled, /set its value directly|differ/);
  const clicked = await ok("browser_click", {
    tab_id: supportTab, index: send, return_state: true, wait_for_selector: ".reply", wait_timeout_ms: 5000,
  });
  assert.match(clicked, /with real mouse input/);
  assert.match(clicked, /readiness: met \(visible_selector, \d+ ms\) selector=\.reply in frame "Support Widget"/);
  const sends = await evaluateIn((url) => url.endsWith("/chat"), "JSON.stringify(window.sends)");
  assert.equal(sends, JSON.stringify([[true, "Where is my payout?"]]), "the press was not a trusted click in the frame");
  const after = await ok("browser_read", { tab_id: supportTab, query: "Assistant:" });
  assert.match(after, /Assistant: thanks, a specialist will follow up\./);

  // Click into the frame's field, then type and edit there, the keys going
  // to the frame through the tab.
  const field = indexOf(await ok("browser_snapshot", { tab_id: supportTab }), 'textarea "Message" \\(in frame "Support Widget"\\)');
  await ok("browser_click", { tab_id: supportTab, index: field });
  await ok("browser_type", { tab_id: supportTab, text: "Thanks!" });
  const pressed = await ok("browser_press_key", { tab_id: supportTab, key: "Backspace" });
  assert.doesNotMatch(pressed, /no text field has focus/, pressed);
  const typed = await evaluateIn((url) => url.endsWith("/chat"), "document.getElementById('msg').value");
  assert.equal(typed, "Thanks");
  const key = await ok("browser_press_key", { tab_id: supportTab, key: "a", modifiers: ["shift"] });
  assert.match(key, /textarea "Message" in frame "Support Widget"/, key);

  const reply = await rpc("tools/call", { name: "browser_screenshot", arguments: { session_id: SESSION, tab_id: supportTab, format: "png", max_width: 0 } });
  assert.notEqual(reply.result?.isError, true, JSON.stringify(reply).slice(0, 400));
  const image = reply.result.content.find((item) => item.type === "image");
  const caption = reply.result.content.find((item) => item.type === "text").text;
  assert.match(caption, /^tab \d+ as Chrome shows it, captured in the background: page \d+×\d+ CSS px/);
  const png = Buffer.from(image.data, "base64");
  assert.equal(png.subarray(1, 4).toString(), "PNG");
  const width = png.readUInt32BE(16);
  assert.ok(width > 200, `image ${width} px wide`);
  if (shotsDir) {
    fs.mkdirSync(shotsDir, { recursive: true });
    fs.writeFileSync(path.join(shotsDir, "frames-background.png"), png);
  }
  const end = await state();
  assert.equal(end.agentActive, false, "the agent's tab became active");
  assert.equal(end.activeId, userTab, "the user's tab stopped being the active one");
  assert.equal(await inWorker("JSON.stringify(__framesFocus)"), "[]", "a Chrome window gained or lost focus");
  assert.equal(frontApp(), front, "another app came to the front");
  await inWorker(`chrome.tabs.remove(${userTab}).then(() => true)`);
  await ok("browser_close_tab", { tab_id: supportTab });
});

check("0.19 tools through the server: text wait, double-click, scroll, console, network, evaluate gate, history", async () => {
  const t = Number(/tab_id=(\d+)/.exec(await ok("browser_open_tab", { url: `${base}/tools19` }))[1]);
  await sleep(300);
  const gone = await ok("browser_snapshot", { tab_id: t, wait_for_text_gone: "Loading…", wait_timeout_ms: 5000 });
  assert.match(gone, /readiness: met/i, gone);
  const query = await ok("browser_snapshot", { tab_id: t, query: "double" });
  const index = Number(/\[(\d+)\][^\n]*Double me/.exec(query)?.[1]);
  assert.ok(Number.isInteger(index), query);
  const clicked = await ok("browser_click", { tab_id: t, index, click_count: 2 });
  assert.match(clicked, /double-click/, clicked);
  assert.equal(await evaluateIn((url) => url.endsWith("/tools19"), "dblout.textContent"), "double-clicked");
  const scrolled = await ok("browser_scroll", { tab_id: t, direction: "down", amount: 10 });
  assert.match(scrolled, /scrolled down 10 in tab \d+: the page is at \d+ of \d+ px/, scrolled);
  const bottom = await ok("browser_scroll", { tab_id: t, to: "bottom" });
  assert.match(bottom, /at the bottom/, bottom);
  const consoleText = await ok("browser_console", { tab_id: t, levels: ["warning"] });
  assert.match(consoleText, /tools19 warning/, consoleText);
  const network = await ok("browser_network", { tab_id: t });
  assert.match(network, /tools19-data\?…/, network);
  assert.doesNotMatch(network, /SECRET/);
  const evaluated = await tool("browser_evaluate", { tab_id: t, expression: "1 + 1" });
  assert.equal(evaluated.isError, true);
  assert.match(evaluated.text, /browser_evaluate is off/);
  const shot = await rpc("tools/call", { name: "browser_screenshot", arguments: { session_id: SESSION, tab_id: t, full_page: true, max_width: 600 } });
  const caption = shot.result.content.find((item) => item.type === "text")?.text ?? "";
  assert.ok(shot.result.content.some((item) => item.type === "image"), JSON.stringify(shot).slice(0, 300));
  assert.match(caption, /clip|viewport point|\+ px/i, caption);
  await ok("browser_navigate", { tab_id: t, url: `${base}/user` });
  await sleep(500);
  const back = await ok("browser_navigate", { tab_id: t, action: "back" });
  assert.match(back, /went back in tab \d+ to .*\/tools19/, back);
  const refused = await tool("browser_navigate", { tab_id: t, action: "reload", url: base });
  assert.equal(refused.isError, true);
  await sleep(500);
  const links = await ok("browser_snapshot", { tab_id: t, query: "report" });
  const link = Number(/\[(\d+)\][^\n]*Get the report/.exec(links)?.[1]);
  assert.ok(Number.isInteger(link), links);
  const downloaded = await ok("browser_download", { tab_id: t, index: link, filename: "e2e-report.txt" });
  assert.match(downloaded, /downloaded e2e-report\.txt/, downloaded);
  assert.equal(fs.readFileSync(path.join(downloadDir, "e2e-report.txt"), "utf8"), "e2e report\n");
  const listed = await ok("browser_list_downloads", {});
  assert.match(listed, /complete .*e2e-report\.txt/, listed);
  await ok("browser_close_tab", { tab_id: t });
});

for (const [name, body] of checks) {
  try {
    await body();
    console.log(`ok   ${name}`);
  } catch (error) {
    failed++;
    console.log(`FAIL ${name}\n     ${error.message}`);
  }
}
await tool("browser_close_all_tabs");
console.log(failed ? `\n${failed} of ${checks.length} failed` : `\n${checks.length} passed`);
site.close();
process.exit(failed ? 1 : 0);
