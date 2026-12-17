#!/usr/bin/env node
// Escape twice stops the agent, over stdio against a built macOS server.
// COMPUTER_USE_TEST_ESCAPE_SIGNAL=1 makes SIGUSR1 count as an Escape press and
// shortens the quiet time that ends the stop to 2 s. Needs no permission:
// a refused action is refused before the Accessibility check.
//
//   node scripts/escape-stop.test.mjs <path to munim-computer-use binary>
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import assert from "node:assert/strict";

const binary = process.argv[2];
if (!binary) {
  console.error("usage: node scripts/escape-stop.test.mjs <server binary>");
  process.exit(2);
}
if (process.platform !== "darwin") {
  console.log("escape-stop: macOS only (the Rust server's state machine has unit tests); skipped");
  process.exit(0);
}

const server = spawn(binary, [], {
  stdio: ["pipe", "pipe", "pipe"],
  env: { ...process.env, COMPUTER_USE_BROWSER: "0", COMPUTER_USE_AGENT_CURSOR: "0", COMPUTER_USE_TEST_ESCAPE_SIGNAL: "1" },
});
let stderr = "";
server.stderr.on("data", (chunk) => (stderr += chunk));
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
const call = async (name, args = {}) => (await request("tools/call", { name, arguments: args })).result;
const text = (result) => result.content.find((item) => item.type === "text")?.text ?? "";
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const press = () => server.kill("SIGUSR1");

await request("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "escape-stop-test", version: "0" } });

// Not armed: no tool call yet, so Escape presses are the user's own business.
press();
await sleep(100);
press();
await sleep(100);
let result = await call("wait", { seconds: 0.05 });
assert.equal(result.isError, false, `an idle server ignores Escape: ${text(result)}`);

// Armed by that call. One press is not a stop.
press();
await sleep(150);
result = await call("wait", { seconds: 0.05 });
assert.equal(result.isError, false, "one Escape does not stop the agent");
await sleep(800); // older than the pair window: this press starts a new pair

// Two presses stop it, and end a wait that is in progress.
const waiting = call("wait", { seconds: 10 });
await sleep(200);
press();
await sleep(150);
press();
const started = Date.now();
result = await waiting;
assert.equal(result.isError, true, "the wait is cut short");
assert.match(text(result), /stopped_by_user/);
assert.ok(Date.now() - started < 1000, "the wait ended promptly");
assert.match(stderr, /pressed Escape twice/);

// Actions are refused; reads still work; run_steps stops at the first acting step.
result = await call("click", { x: 10, y: 10 });
assert.equal(result.isError, true);
assert.match(text(result), /^error: stopped_by_user: .*ask them what to do next\.$/);
result = await call("clipboard_read");
assert.equal(result.isError, false, `a read-only tool is allowed: ${text(result)}`);
result = await call("run_steps", { steps: [{ tool: "clipboard_write", args: { text: "x" } }] });
assert.equal(result.isError, true, "run_steps is an action");
assert.match(text(result), /stopped_by_user/);

// Quiet for longer than the (test-shortened) 2 s: the stop ends.
await sleep(2300);
result = await call("wait", { seconds: 0.05 });
assert.equal(result.isError, false, `the stop ends once the agent went quiet: ${text(result)}`);

server.stdin.end();
console.log("escape-stop: all checks passed");
