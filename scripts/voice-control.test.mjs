#!/usr/bin/env node
// voice_control over stdio against a built server, with synthesized speech in
// place of the microphone (COMPUTER_USE_VOICE_FILE). Skips where the system has
// no recognizer or does not allow it. Windows and macOS.
//
//   node scripts/voice-control.test.mjs <path to munim-computer-use binary>
import { execFileSync, spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import assert from "node:assert/strict";

const binary = process.argv[2];
if (!binary) {
  console.error("usage: node scripts/voice-control.test.mjs <server binary>");
  process.exit(2);
}
const dir = mkdtempSync(path.join(tmpdir(), "cu-voice-"));

/** Speech for `lines`, with a pause after each. */
function speech(name, lines) {
  if (process.platform === "darwin") {
    const file = path.join(dir, name + ".aiff");
    execFileSync("say", ["-v", "Samantha", "-o", file, lines.map((line) => line + " [[slnc 2500]]").join(" ")]);
    return file;
  }
  const file = path.join(dir, name + ".wav");
  const script = `
Add-Type -AssemblyName System.Speech
$format = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, 'Sixteen', 'Mono')
$voice = New-Object System.Speech.Synthesis.SpeechSynthesizer
$voice.SetOutputToWaveFile($env:MCU_WAV, $format)
$prompt = New-Object System.Speech.Synthesis.PromptBuilder
foreach ($line in $env:MCU_LINES -split '\\|') { $prompt.AppendText($line); $prompt.AppendBreak([TimeSpan]::FromSeconds(2.5)) }
$voice.Speak($prompt); $voice.Dispose()`;
  execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], {
    env: { ...process.env, MCU_WAV: file, MCU_LINES: lines.join("|") },
  });
  return file;
}

function server(file) {
  const child = spawn(binary, [], {
    stdio: ["pipe", "pipe", "ignore"],
    env: { ...process.env, COMPUTER_USE_VOICE_FILE: file, COMPUTER_USE_BROWSER: "0", COMPUTER_USE_AGENT_CURSOR: "0" },
  });
  const pending = new Map();
  createInterface({ input: child.stdout }).on("line", (line) => {
    const message = JSON.parse(line);
    pending.get(message.id)?.(message);
    pending.delete(message.id);
  });
  let nextId = 0;
  const request = (method, params) =>
    new Promise((resolve) => {
      const id = ++nextId;
      pending.set(id, resolve);
      child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });
  const call = async (name, args = {}) => {
    const { result } = await request("tools/call", { name, arguments: args });
    return { isError: result.isError === true, text: result.content.map((item) => item.text ?? "").join("\n") };
  };
  /** Work until what was said meanwhile matches. */
  const until = async (pattern) => {
    let all = "";
    for (let tries = 0; tries < 80; tries++) {
      all += (await call("wait", { seconds: 0.25 })).text + "\n";
      if (pattern.test(all)) return all;
    }
    assert.fail(`never heard ${pattern}: ${all}`);
  };
  return { child, call, until };
}

class Skip extends Error {}

/** One server per scene, all scenes at once. */
async function scene(name, lines, args, run) {
  const it = server(speech(name, lines));
  try {
    const started = await it.call("voice_control", { action: "start", language: "en-US", ...args });
    if (started.isError && /no speech recognizer|not allowed|permission|not available/.test(started.text)) throw new Skip(started.text);
    assert.match(started.text, /^voice control is on \(en-US\)/, started.text);
    await run(it);
  } finally {
    it.child.kill();
  }
}

const probe = { app: "no-such-app-for-voice-test" };
const scenes = [
  scene("work", ["Open the calculator", "Stop"], {}, async ({ call, until }) => {
    const said = await until(/then "stop"|working: "stop"/i);
    assert.match(said, /the person said while you were working: "open the calculator"/i);
    const refused = await call("activate_app", probe);
    assert.ok(refused.isError && refused.text.includes('the person at the computer said "stop"'), refused.text);
    assert.ok(!(await call("list_displays")).text.includes("stopped_by_user"), "looking still works");
    const heard = await call("listen", { timeout_seconds: 1 });
    assert.match(heard.text, /voice control is still on/, heard.text);
    const after = await call("activate_app", probe);
    assert.ok(!after.text.includes("stopped_by_user"), "listening lifts the stop: " + after.text);
    assert.match((await call("voice_control", { action: "stop" })).text, /microphone is closed/);
    assert.match((await call("voice_control", { action: "stop" })).text, /was not on/);
  }),
  scene("answer", ["Type hello world in the search box"], {}, async ({ call }) => {
    const heard = await call("listen", { timeout_seconds: 20 });
    assert.match(heard.text, /^heard: ".*hello world.*search box"/i, heard.text);
  }),
  scene("wake", ["The weather is nice today", "Computer, open the calculator"], { wake_word: "computer" }, async ({ call }) => {
    const heard = await call("listen", { timeout_seconds: 25 });
    assert.match(heard.text, /^heard: "open the calculator"/i, heard.text);
  }),
  scene("off", ["Stop listening"], {}, async ({ call, until }) => {
    await until(/voice control is off: the person turned it off by voice/);
    assert.match((await call("voice_control", { action: "stop" })).text, /was not on/);
  }),
];

const results = await Promise.allSettled(scenes);
const failed = results.filter((result) => result.status === "rejected");
const skipped = failed.filter((result) => result.reason instanceof Skip);
if (skipped.length === results.length) {
  console.log("voice control SKIPPED: " + skipped[0].reason.message);
} else {
  for (const result of failed) console.error(result.reason);
  if (failed.length) process.exitCode = 1;
  else console.log("voice control OK: instructions, speech during work, stop, wake word, turning it off by voice");
}
// A recognizer ends just after its server, and holds its recording until then.
try {
  rmSync(dir, { recursive: true, force: true, maxRetries: 25, retryDelay: 200 });
} catch (error) {
  console.warn("left behind: " + error.message);
}
