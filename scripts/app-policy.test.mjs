#!/usr/bin/env node
// The user's app rules over stdio against a built server (#126): listings must
// not read an app the rules keep from the agent, and an action cannot reach one
// by naming it. Needs no permission: refusals come before any accessibility call.
//
//   node scripts/app-policy.test.mjs <path to munim-computer-use binary>
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import assert from "node:assert/strict";

const binary = process.argv[2];
if (!binary) {
  console.error("usage: node scripts/app-policy.test.mjs <server binary>");
  process.exit(2);
}
const dir = mkdtempSync(path.join(tmpdir(), "cu-policy-"));
const policy = path.join(dir, "policy.json");
writeFileSync(policy, JSON.stringify({ apps: { "*": "block" } }));
const server = spawn(binary, [], {
  stdio: ["pipe", "pipe", "ignore"],
  env: { ...process.env, COMPUTER_USE_POLICY: policy, COMPUTER_USE_BROWSER: "0", COMPUTER_USE_AGENT_CURSOR: "0" },
});
const pending = new Map();
createInterface({ input: server.stdout }).on("line", (line) => {
  const message = JSON.parse(line);
  pending.get(message.id)?.(message);
  pending.delete(message.id);
});
let nextId = 0;
const request = (method, params) =>
  new Promise((resolve) => {
    const id = ++nextId;
    pending.set(id, resolve);
    server.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
  });
const call = async (name, args = {}) => {
  const { result } = await request("tools/call", { name, arguments: args });
  return { isError: result.isError === true, text: result.content.find((item) => item.type === "text")?.text ?? "" };
};

try {
  await request("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "app-policy-test", version: "0" } });

  const apps = await call("list_apps");
  assert.doesNotMatch(apps.text, /windows=\d|window="/, "list_apps gives no window facts under a block-everything rule");
  const all = await call("list_windows");
  assert.doesNotMatch(all.text, /^w\d+ /m, all.text);
  const nothing = await call("list_windows", { app: null });
  assert.doesNotMatch(nothing.text, /^w\d+ /m, "app: null is no way around the rules");
  const number = await call("list_windows", { app: 7 });
  assert.ok(number.isError && number.text.includes("app must be a string"), number.text);

  if (process.platform === "darwin") {
    assert.match(apps.text, /Finder.*\(blocked by the user's rules\)/, apps.text);
    for (const [tool, args] of [
      ["type_text", { text: "x" }],
      ["press_key", { key: "f13" }],
      ["scroll", { direction: "down", amount: 1 }],
      ["click", { x: 5, y: 5 }],
      ["right_click", { x: 5, y: 5 }],
      ["drag", { from_x: 5, from_y: 5, to_x: 6, to_y: 5 }],
    ]) {
      const result = await call(tool, { app: "com.apple.finder", ...args });
      assert.ok(result.isError && result.text.includes("blocked by the user's Computer Use policy"), tool + ": " + result.text);
    }
  }

  // Rules of the same length, one right after the other: file times may not
  // tell them apart, and the later one must still hold at once.
  const twin = { darwin: "com.apple.TextEdit", win32: "Notepad" }[process.platform];
  for (let round = 0; twin && round < 20; round++) {
    writeFileSync(policy, JSON.stringify({ apps: { "*": "allow" } }));
    await call("list_windows", { app: 7 });
    await call("list_apps");
    writeFileSync(policy, JSON.stringify({ apps: { "*": "block" } }));
    const refused = await call("launch_app", { app: twin });
    assert.ok(refused.isError && refused.text.includes("is blocked by"), `round ${round}: ${refused.text}`);
  }

  // read (#140): the agent may look, and nothing it can call acts. The file is
  // re-read when its size or time changes.
  writeFileSync(policy, JSON.stringify({ apps: { "*": "read" } }, null, 2));
  const readOnly = /is read-only under the user's Computer Use policy/;
  const listed = await call("list_apps");
  assert.doesNotMatch(listed.text, /blocked by the user's rules/, listed.text);
  const open = await call("list_windows");
  assert.doesNotMatch(open.text, /left out/, "a read-only app's windows are listed");
  const installed = { darwin: "com.apple.TextEdit", win32: "Notepad" }[process.platform];
  if (installed) {
    const launched = await call("launch_app", { app: installed });
    assert.ok(launched.isError && readOnly.test(launched.text), "launch_app: " + launched.text);
  }
  if (process.platform === "darwin") {
    assert.match(listed.text, /Finder.*windows=\d+.*\(read-only by the user's rules\)/, listed.text);
    const finder = { app: "com.apple.finder" };
    const looked = await call("get_app_state", { ...finder, ocr: "never" });
    assert.ok(!looked.isError, "get_app_state: " + looked.text);
    const window = open.text.match(/^w(\d+) /m)?.[1];
    const element = looked.text.match(/\[(e\d+)\]/)?.[1];
    for (const [tool, args] of [
      ["type_text", { text: "x" }],
      ["press_key", { key: "f13" }],
      ["type_text", { ...finder, text: "x" }],
      ["press_key", { ...finder, key: "f13" }],
      ["scroll", { ...finder, direction: "down", amount: 1 }],
      ["click", { ...finder, x: 5, y: 5 }],
      ["right_click", { ...finder, x: 5, y: 5 }],
      ["drag", { ...finder, from_x: 5, from_y: 5, to_x: 6, to_y: 5 }],
      ["invoke_menu", { ...finder, path: ["View", "Show Path Bar"] }],
      ["activate_app", finder],
      ["launch_app", finder],
      ...(window ? [["set_window", { window_id: Number(window), state: "minimize" }]] : []),
      ...(element
        ? [
            ["click", { element_id: element }],
            ["right_click", { element_id: element }],
            ["hover", { element_id: element }],
            ["scroll", { element_id: element, direction: "down" }],
            ["drag", { from_element_id: element, to_x: 5, to_y: 5 }],
            ["type_text", { element_id: element, text: "x" }],
            ["set_value", { element_id: element, value: "x" }],
            ["select_text", { element_id: element }],
            ["perform_action", { element_id: element, action: "press" }],
            ["run_steps", { steps: [{ tool: "click", args: { element_id: element } }] }],
          ]
        : []),
    ]) {
      const { result } = await request("tools/call", { name: tool, arguments: args });
      const text = result.content.map((item) => item.text ?? "").join("\n");
      assert.ok(result.isError && readOnly.test(text), tool + ": " + text);
    }
  }
  // A window out of sight must stay there. Only on a CI Mac: it opens, and in
  // the end quits, TextEdit.
  if (process.platform === "darwin" && process.env.CI) {
    const note = path.join(dir, "read-only.txt");
    writeFileSync(note, "look, do not touch");
    writeFileSync(policy, "{}");
    const app = "com.apple.TextEdit";
    const opened = await call("launch_app", { app, open: [note] });
    assert.ok(!opened.isError, opened.text);
    const line = async () => (await call("list_windows", { app })).text.split("\n").find((item) => item.includes("read-only")) ?? "";
    for (let tries = 0; tries < 40 && !(await line()); tries++) await call("wait", { seconds: 0.25 });
    const id = Number((await line()).match(/^w(\d+)/)?.[1]);
    assert.ok(id, "TextEdit shows the note");
    await call("set_window", { window_id: id, state: "minimize" });
    assert.match(await line(), /, minimized/);
    writeFileSync(policy, JSON.stringify({ apps: { TextEdit: "read" } }));
    const shot = await call("screenshot", { app });
    assert.ok(shot.isError && shot.text.includes("not move or restore its windows"), "screenshot: " + shot.text);
    const read = await call("get_app_state", { app });
    assert.ok(!read.isError && read.text.includes("(minimized)"), "get_app_state: " + read.text);
    for (const [tool, args] of [
      ["set_window", { window_id: id, state: "normal" }],
      ["quit_app", { app, force: true }],
    ]) {
      const refused = await call(tool, args);
      assert.ok(refused.isError && readOnly.test(refused.text), tool + ": " + refused.text);
    }
    assert.match(await line(), /, minimized/, "nothing brought it back");
    writeFileSync(policy, "{}");
    await call("quit_app", { app, force: true });
    console.log("a read-only app's minimized window stayed minimized");
  }
  for (const broken of [{ sites: { "*": "read" } }, { foreground: "read" }, { evaluate: "read" }]) {
    writeFileSync(policy, JSON.stringify(broken));
    const refused = await call("launch_app", { app: installed ?? "nothing" });
    if (installed) assert.ok(refused.isError && refused.text.includes("is invalid"), "read is for apps only: " + refused.text);
  }
  console.log("app policy OK: listings and named apps follow the user's rules, and read-only apps are never acted in");
} finally {
  server.kill();
  rmSync(dir, { recursive: true, force: true });
}
