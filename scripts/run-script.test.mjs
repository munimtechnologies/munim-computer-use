#!/usr/bin/env node
// run_script over stdio against a built server, on any platform: tool calls,
// log lines, the return value, max_calls, timeout_ms (an endless loop must
// stop), thrown errors, and the tools a script may not call. Uses only wait
// and clipboard_* calls, which need no permission or open app.
//
//   node scripts/run-script.test.mjs <path to munim-computer-use binary>
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import assert from "node:assert/strict";

const binary = process.argv[2];
if (!binary) {
  console.error("usage: node scripts/run-script.test.mjs <server binary>");
  process.exit(2);
}

const server = spawn(binary, [], { stdio: ["pipe", "pipe", "inherit"], env: { ...process.env, COMPUTER_USE_BROWSER: "0", COMPUTER_USE_AGENT_CURSOR: "0" } });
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
const call = async (name, args) => (await request("tools/call", { name, arguments: args })).result;
const run = (args) => call("run_script", args);
const texts = (result) => result.content.filter((item) => item.type === "text").map((item) => item.text);

await request("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "run-script-test", version: "0" } });
const { tools } = (await request("tools/list", {})).result;
assert.ok(tools.some((tool) => tool.name === "run_script"), "run_script is advertised");

// Put the user's clipboard back afterwards (plain text only, like the tools).
const saved = await call("clipboard_read", { max_chars: 100000 });
const savedText = saved.isError || saved.content[0].text === "(the clipboard holds no text)" ? null : saved.content[0].text;

try {
  const marker = `run-script ${process.pid}`;
  // Calls, logs, a loop and a return value.
  let result = await run({
    script: `
      const w = call('clipboard_write', { text: ${JSON.stringify(marker)} });
      log('wrote', w.isError ? 'failed' : 'ok');
      let waits = 0;
      for (let i = 0; i < 3; i++) { if (!call('wait', { seconds: 0.01 }).isError) waits++; }
      const r = call('clipboard_read', {});
      return { waits, read: r.text.includes(${JSON.stringify(marker)}) };`,
  });
  assert.equal(result.isError, false, texts(result).join("\n"));
  let lines = texts(result);
  assert.match(lines[0], /^ran script: 5 tool calls in \d+ ms$/);
  assert.equal(lines[1], "log:\nwrote ok");
  assert.equal(lines[2], 'returned: {"waits":3,"read":true}');

  // A failing tool is a result, not an exception.
  result = await run({ script: "const r = call('wait', { seconds: -1 }); return r.isError;" });
  assert.equal(result.isError, false);
  assert.equal(texts(result).at(-1), "returned: true");

  // max_calls: the next call throws, and an uncaught throw fails the script.
  result = await run({ script: "for (let i = 0; i < 10; i++) call('wait', { seconds: 0.01 }); return 'never';", max_calls: 3 });
  assert.equal(result.isError, true);
  assert.match(texts(result)[0], /^ran script: 3 tool calls in \d+ ms; threw: .*max_calls \(3\) reached/);

  // An endless loop with no tool calls is stopped at timeout_ms.
  const before = Date.now();
  result = await run({ script: "while (true) {}", timeout_ms: 500 });
  const took = Date.now() - before;
  assert.equal(result.isError, true);
  assert.match(texts(result)[0], /stopped after 500 ms|timeout/i, texts(result)[0]);
  assert.ok(took < 5000, `the endless loop stopped (${took} ms)`);

  // A thrown error is reported with its message.
  result = await run({ script: "throw new Error('boom')" });
  assert.equal(result.isError, true);
  assert.match(texts(result)[0], /threw: Error: boom/);

  // The context is the bare language: no timers, network, modules or process.
  result = await run({
    script: "return [typeof setTimeout, typeof setInterval, typeof fetch, typeof XMLHttpRequest, typeof require, typeof process].every((type) => type === 'undefined');",
  });
  assert.equal(texts(result).at(-1), "returned: true");

  // Batch and recording tools cannot be called from a script.
  for (const tool of ["run_script", "run_steps", "start_recording", "stop_recording"]) {
    result = await run({ script: `call('${tool}', {})` });
    assert.equal(result.isError, true, tool);
    assert.match(texts(result)[0], new RegExp(`run_script cannot call ${tool}`));
  }
  result = await run({ script: "call('no_such_tool', {})" });
  assert.match(texts(result)[0], /unknown tool 'no_such_tool'/);

  // run_steps refuses run_script as a step.
  result = await call("run_steps", { steps: [{ tool: "run_script", args: { script: "1" } }] });
  assert.equal(result.isError, true);
  assert.match(texts(result)[0], /run_script cannot run inside run_steps/);

  // Arguments are checked before anything runs.
  result = await run({ script: "return 1", max_calls: 0 });
  assert.match(texts(result)[0], /max_calls must be an integer from 1 to 1000/);
  result = await run({});
  assert.match(texts(result)[0], /missing required argument 'script'/);
} finally {
  if (savedText !== null) await call("clipboard_write", { text: savedText });
  server.stdin.end();
}
console.log("run_script OK: calls, logs, return value, max_calls, timeout, throws, forbidden tools");
