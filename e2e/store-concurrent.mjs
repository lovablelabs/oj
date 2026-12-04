// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// Two `oj dev --store` processes on one empty store at once, two checkouts
// of one app, hammered in parallel: every module serves the same bytes from
// both, no entry in the store is torn and no temp file is left behind. One
// server is then killed mid-burst (SIGKILL, as a sandbox dies) and a third
// boots in its place over the same store and serves the same bytes.

import { spawn, execSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { rmrf } from "./util.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.join(here, "..");
const oj = path.join(repo, "target", "debug", "oj");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

execSync("cargo build -p oj", { cwd: repo, stdio: "inherit" });

const store = fs.mkdtempSync(path.join(os.tmpdir(), "oj-concurrent-store-"));
const modulesDir = path.join(store, "v1", "modules");
// Every temp dir this run makes, removed at exit.
const tempDirs = [store];
const MODULES = 24;

function makeApp(label) {
  const app = fs.mkdtempSync(path.join(os.tmpdir(), `oj-concurrent-${label}-`));
  tempDirs.push(app);
  fs.mkdirSync(path.join(app, "src"), { recursive: true });
  fs.writeFileSync(path.join(app, "package.json"), JSON.stringify({ name: "concurrent", version: "1.0.0" }));
  fs.writeFileSync(path.join(app, "package-lock.json"), JSON.stringify({ lockfileVersion: 3 }));
  fs.writeFileSync(
    path.join(app, "index.html"),
    `<!doctype html><html><head><title>c</title></head><body><script type="module" src="/src/main.ts"></script></body></html>`,
  );
  const imports = [];
  for (let i = 0; i < MODULES; i++) {
    fs.writeFileSync(
      path.join(app, "src", `m${i}.ts`),
      `import { base } from "./base";\nexport const m${i}: string = base + "-" + ${i} + "-" + ${"x".repeat(40)}.length;\n`,
    );
    imports.push(`import { m${i} } from "./m${i}";`);
  }
  fs.writeFileSync(path.join(app, "src", "base.ts"), `export const base: string = "base";\n`);
  fs.writeFileSync(
    path.join(app, "src", "main.ts"),
    `${imports.join("\n")}\nconsole.log(${Array.from({ length: MODULES }, (_, i) => `m${i}`).join(", ")});\n`,
  );
  return app;
}

const urls = ["/src/main.ts", "/src/base.ts", ...Array.from({ length: MODULES }, (_, i) => `/src/m${i}.ts`)];

function start(app, port) {
  const log = path.join(app, `server-${port}.log`);
  const fd = fs.openSync(log, "a");
  const proc = spawn(oj, ["dev", app, "--port", String(port), "--store"], {
    stdio: ["ignore", fd, fd],
    env: { ...process.env, OJ_STORE_DIR: store },
  });
  return { proc, port, log };
}

async function waitUp(server) {
  for (let i = 0; i < 200; i++) {
    try {
      if ((await fetch(`http://localhost:${server.port}/`)).ok) return;
    } catch {}
    if (server.proc.exitCode !== null) break;
    await sleep(100);
  }
  throw new Error(`server on ${server.port} never came up:\n${fs.readFileSync(server.log, "utf8").slice(-2000)}`);
}

async function burst(server) {
  const shuffled = [...urls].sort(() => Math.random() - 0.5);
  const bodies = await Promise.all(
    shuffled.map(async (url) => {
      const r = await fetch(`http://localhost:${server.port}${url}`);
      assert.equal(r.status, 200, `${url} on ${server.port}`);
      return [url, await r.text()];
    }),
  );
  return new Map(bodies);
}

function kill(server) {
  try {
    execSync(`pkill -P ${server.proc.pid}`);
  } catch {}
  try {
    server.proc.kill("SIGKILL");
  } catch {}
}

function storeEntries() {
  const out = [];
  let shards;
  try {
    shards = fs.readdirSync(modulesDir);
  } catch {
    return out;
  }
  for (const shard of shards) {
    for (const f of fs.readdirSync(path.join(modulesDir, shard))) out.push(path.join(modulesDir, shard, f));
  }
  return out;
}

function checkStoreWhole(when) {
  const entries = storeEntries();
  const tmp = entries.filter((p) => path.basename(p).includes("tmp"));
  assert.equal(tmp.length, 0, `${when}: temp files left in the store: ${tmp.join(", ")}`);
  for (const p of entries) {
    let parsed;
    try {
      parsed = JSON.parse(fs.readFileSync(p, "utf8"));
    } catch (e) {
      assert.fail(`${when}: torn entry ${p}: ${e.message}`);
    }
    assert.equal(typeof parsed.code, "string", `${when}: ${p} is no module`);
  }
  return entries.length;
}

let failed = false;
const servers = [];
try {
  const appA = makeApp("a");
  const appB = makeApp("b");
  const a = start(appA, 5331);
  const b = start(appB, 5332);
  servers.push(a, b);
  await Promise.all([waitUp(a), waitUp(b)]);

  // Both servers compile the same cold app at once and race into the store.
  for (let round = 0; round < 4; round++) {
    const [fromA, fromB] = await Promise.all([burst(a), burst(b)]);
    for (const url of urls) {
      assert.equal(fromB.get(url), fromA.get(url), `round ${round}: ${url} differs between the servers`);
      assert.ok(!fromA.get(url).includes(appA) && !fromA.get(url).includes(appB), `${url} names a checkout`);
    }
  }
  const settled = checkStoreWhole("after the bursts");
  assert.ok(settled >= urls.length, `expected at least ${urls.length} entries, got ${settled}`);

  // A kills mid-burst; B keeps serving; C boots over the same store in A's place.
  const dying = burst(a).catch(() => null);
  await sleep(30);
  kill(a);
  await dying;
  const stillB = await burst(b);
  checkStoreWhole("after the kill");
  const c = start(appA, 5333);
  servers.push(c);
  await waitUp(c);
  const fromC = await burst(c);
  for (const url of urls) assert.equal(fromC.get(url), stillB.get(url), `${url} differs after the restart`);
  checkStoreWhole("after the restart");
  console.log(`PASS store-concurrent (${urls.length} modules, ${settled} store entries, a kill survived)`);
} catch (err) {
  failed = true;
  console.error(`FAIL store-concurrent: ${err.message}`);
} finally {
  for (const s of servers) kill(s);
  await sleep(300);
  for (const dir of tempDirs) await rmrf(dir);
  process.exit(failed ? 1 : 0);
}
