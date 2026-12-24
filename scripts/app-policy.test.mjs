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
  console.log("app policy OK: listings and named apps follow the user's rules");
} finally {
  server.kill();
  rmSync(dir, { recursive: true, force: true });
}
