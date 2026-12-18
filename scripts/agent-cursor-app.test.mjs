#!/usr/bin/env node
// The agent pointer's overlay app is always validly signed (#122).
//
// A bundle whose signature does not bind its Info.plist and seal its resources
// is refused by Launch Services, and Gatekeeper shows "MunimAgentCursor.app is
// damaged" on every pointer start. `munim-computer-use agent-cursor-app` finds
// or builds the bundle the server would launch, without launching it. Needs no
// permission and no window server.
//
//   node scripts/agent-cursor-app.test.mjs <path to munim-computer-use binary>
import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import assert from "node:assert/strict";

const binary = process.argv[2] && resolve(process.argv[2]);
if (!binary) {
  console.error("usage: node scripts/agent-cursor-app.test.mjs <server binary>");
  process.exit(2);
}
if (process.platform !== "darwin") {
  console.log("agent-cursor-app: macOS only; skipped");
  process.exit(0);
}

const root = mkdtempSync(join(tmpdir(), "mcu-overlay-"));
const support = join(root, "support");
const appName = "MunimAgentCursor.app";
const exeIn = (app) => join(app, "Contents", "MacOS", "MunimAgentCursor");

const run = (bin) => {
  const result = spawnSync(bin, ["agent-cursor-app"], {
    env: { ...process.env, COMPUTER_USE_SUPPORT_DIR: support },
    encoding: "utf8",
  });
  assert.equal(result.status, 0, `agent-cursor-app exited ${result.status}: ${result.stderr}`);
  return { ...JSON.parse(result.stdout), stderr: result.stderr };
};
const verifies = (app) =>
  spawnSync("codesign", ["--verify", "--deep", "--strict", app], { encoding: "utf8" });
const ino = (path) => statSync(path).ino;
let passed = 0;
const check = (name, fn) => {
  fn();
  passed += 1;
  console.log(`ok - ${name}`);
};

try {
  const built = join(support, appName);

  check("a bare binary gets a sealed bundle in the support directory", () => {
    const first = run(binary);
    assert.equal(first.path, built);
    assert.equal(first.sealed, true);
    const verify = verifies(built);
    assert.equal(verify.status, 0, `codesign --verify: ${verify.stderr}`);
    const info = execFileSync("codesign", ["-dv", built], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
    assert.doesNotMatch(info, /not bound/);
    const xattrs = execFileSync("xattr", [exeIn(built)], { encoding: "utf8" });
    assert.doesNotMatch(xattrs, /com\.apple\.quarantine/);
  });

  check("the same binary reuses the bundle", () => {
    const before = ino(exeIn(built));
    run(binary);
    assert.equal(ino(exeIn(built)), before, "rebuilt although nothing changed");
  });

  check("a changed binary rebuilds it", () => {
    const changed = join(root, "changed", "munim-computer-use");
    mkdirSync(join(root, "changed"));
    cpSync(binary, changed);
    execFileSync("codesign", ["--force", "--sign", "-", "--identifier", "mcu-test", changed]);
    const before = ino(exeIn(built));
    const result = run(changed);
    assert.equal(result.sealed, true);
    assert.notEqual(ino(exeIn(built)), before, "kept a bundle built from another binary");
    run(binary); // back to the binary under test
  });

  check("a broken seal is repaired", () => {
    // What 0.20.0 and earlier left behind: Info.plist next to a lone-file signature.
    rmSync(join(built, "Contents", "_CodeSignature"), { recursive: true, force: true });
    cpSync(binary, exeIn(built));
    assert.notEqual(verifies(built).status, 0, "test setup: the bundle should be unsealed");
    const result = run(binary);
    assert.equal(result.sealed, true);
    assert.equal(verifies(built).status, 0);
  });

  const shipped = join(root, "shipped");
  const shippedBinary = join(shipped, "munim-computer-use");
  const sibling = join(shipped, appName);
  mkdirSync(shipped);
  cpSync(binary, shippedBinary);
  cpSync(built, sibling, { recursive: true });

  check("a sealed bundle beside the binary is used as shipped", () => {
    const before = readFileSync(exeIn(sibling));
    const beforeIno = ino(exeIn(sibling));
    const result = run(shippedBinary);
    assert.equal(result.path, sibling);
    assert.equal(result.sealed, true);
    assert.equal(ino(exeIn(sibling)), beforeIno, "the shipped bundle's executable was replaced");
    assert.deepEqual(readFileSync(exeIn(sibling)), before);
  });

  check("an unsealed bundle beside the binary is left alone", () => {
    const plist = join(sibling, "Contents", "Info.plist");
    writeFileSync(plist, readFileSync(plist, "utf8").replace("<string>1</string>", "<string>2</string>"));
    const before = readFileSync(exeIn(sibling));
    const result = run(shippedBinary);
    assert.equal(result.path, built);
    assert.equal(result.sealed, true);
    assert.match(result.stderr, /not validly signed/);
    assert.deepEqual(readFileSync(exeIn(sibling)), before);
  });

  console.log(`agent-cursor-app: ${passed} checks passed`);
} finally {
  rmSync(root, { recursive: true, force: true });
}
