// SPDX-License-Identifier: MIT

// The module runner @cloudflare/vite-plugin hands to workerd, as the plugin
// host patches it (plugin-host.mjs RUNNER_REVALIDATION_PATCHES and
// RUNNER_PREFETCH_PATCHES): the runner asks the dev
// server about a held module only across a generation its HMR payloads
// advance. The patch is applied to the fixture's copy of the runner and the
// runner driven in Node over a fake transport. Skips when the cloudflare-deps
// fixture is not installed.
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const HOST = fileURLToPath(new URL("../../crates/oj_server/src/assets/plugin-host.mjs", import.meta.url));
const RUNNER = fileURLToPath(
  new URL(
    "../fixtures/cloudflare-deps/node_modules/@cloudflare/vite-plugin/dist/workers/runner-worker/module-runner.js",
    import.meta.url,
  ),
);
const skip = existsSync(RUNNER) ? false : "npm ci --prefix e2e/fixtures/cloudflare-deps";

// plugin-host.mjs's runner patch groups and patchModuleRunner, lifted out of
// the module, which runs as the host when imported.
function patcher() {
  const host = readFileSync(HOST, "utf8");
  const start = host.indexOf("const RUNNER_REVALIDATION_PATCHES = [");
  const end = host.indexOf("globalThis.__ojRunnerModule = patchModuleRunner;");
  assert.ok(start > 0 && end > start, "the runner patch groups and patchModuleRunner sit in plugin-host.mjs");
  const phases = [];
  const patch = new Function("hostPhase", `${host.slice(start, end)}\nreturn patchModuleRunner;`)((label) =>
    phases.push(label),
  );
  return { patch, phases };
}

let runnerModule;
async function patchedRunner() {
  if (runnerModule) return runnerModule;
  const { patch, phases } = patcher();
  const out = patch(readFileSync(RUNNER, "utf8"));
  assert.deepEqual(
    phases,
    ["runner revalidation: off until a hot update", "runner static imports: prefetched"],
    "every patch applied",
  );
  const file = join(mkdtempSync(join(tmpdir(), "oj-runner-generation-")), "module-runner.mjs");
  writeFileSync(file, out);
  runnerModule = await import(pathToFileURL(file).href);
  return runnerModule;
}

// A runner over a fake dev server: `code` is what a module's fetch answers
// (the runner's own rewritten form, as of the request), `held` answers
// `{ cache: true }` for a module the runner says it holds, `fetches` counts
// each ask, and a fetch of a url in `delay` resolves only when its release is
// called. A module the runner held and asks about again comes back
// `invalidate: true`, as Vite's fetchModule answers after a new transform.
async function makeRunner() {
  const { ModuleRunner, ESModulesEvaluator } = await patchedRunner();
  const server = { code: new Map(), held: new Set(), fetches: [], delay: new Map(), deliver: null };
  const transport = {
    connect({ onMessage }) {
      server.deliver = onMessage;
    },
    disconnect() {},
    send() {},
    async invoke(payload) {
      const { name, data } = payload.data;
      if (name === "getBuiltins") return { result: [] };
      assert.equal(name, "fetchModule");
      const [url, , { cached }] = data;
      server.fetches.push(url);
      const code = server.code.get(url);
      if (server.delay.has(url)) await new Promise((release) => server.delay.set(url, release));
      if (cached && server.held.has(url)) return { result: { cache: true } };
      return { result: { code, id: url, url, file: url, invalidate: cached } };
    },
  };
  const runner = new ModuleRunner({ transport, hmr: true, sourcemapInterceptor: false }, new ESModulesEvaluator());
  // A payload the fake transport delivers, handled when the runner's queue
  // gets to it.
  server.payload = async (payload) => {
    server.deliver(payload);
    await new Promise((r) => setTimeout(r, 20));
  };
  return { runner, server };
}

const value = (v) => `__vite_ssr_exports__.value = ${JSON.stringify(v)};`;

test("a held module is not asked about again on a later import", { skip }, async () => {
  const { runner, server } = await makeRunner();
  server.code.set("/a.js", value("v1"));
  assert.equal((await runner.import("/a.js")).value, "v1");
  assert.equal((await runner.import("/a.js")).value, "v1");
  assert.deepEqual(server.fetches, ["/a.js"]);
  await runner.close();
});

test("a reply that lands after a payload advanced the generation is asked about again", { skip }, async () => {
  const { runner, server } = await makeRunner();
  server.code.set("/a.js", value("v1"));
  server.delay.set("/a.js", null);
  const first = runner.import("/a.js");
  first.catch(() => {});
  for (let i = 0; typeof server.delay.get("/a.js") !== "function"; i++) {
    assert.ok(i < 1000, "the fetch of /a.js went out");
    await new Promise((r) => setTimeout(r, 1));
  }
  // The edit lands while the fetch is out: the server's payload goes out,
  // then the old reply arrives.
  await server.payload({ type: "update", updates: [] });
  server.code.set("/a.js", value("v2"));
  server.delay.get("/a.js")();
  server.delay.delete("/a.js");
  assert.equal((await first).value, "v1", "the in-flight reply is the old code");
  assert.equal((await runner.import("/a.js")).value, "v2", "the next import asks again and gets the edit");
  assert.deepEqual(server.fetches, ["/a.js", "/a.js"]);
  await runner.close();
});

test("the host's oj:invalidated payload advances the generation like an update", { skip }, async () => {
  const { runner, server } = await makeRunner();
  server.code.set("/a.js", value("v1"));
  assert.equal((await runner.import("/a.js")).value, "v1");
  server.code.set("/a.js", value("v2"));
  await server.payload({ type: "custom", event: "oj:invalidated" });
  assert.equal((await runner.import("/a.js")).value, "v2");
  assert.deepEqual(server.fetches, ["/a.js", "/a.js"]);
  await runner.close();
});

test("a module the server confirms as held is stamped, and not asked about again", { skip }, async () => {
  const { runner, server } = await makeRunner();
  server.code.set("/a.js", value("v1"));
  assert.equal((await runner.import("/a.js")).value, "v1");
  await server.payload({ type: "prune", paths: [] });
  server.held.add("/a.js");
  assert.equal((await runner.import("/a.js")).value, "v1", "asked once after the payload, confirmed held");
  assert.equal((await runner.import("/a.js")).value, "v1");
  assert.deepEqual(server.fetches, ["/a.js", "/a.js"], "the confirmation stamped the module");
  await runner.close();
});

test("a fetched module's static imports are fetched before it runs", { skip }, async () => {
  const { runner, server } = await makeRunner();
  // /a.js as the rewrite leaves it: two imports, awaited in order.
  server.code.set(
    "/a.js",
    'const __vite_ssr_import_0__ = await __vite_ssr_import__("/b.js", { importedNames: ["value"] });\n' +
      'const __vite_ssr_import_1__ = await __vite_ssr_import__("/c.js", { importedNames: ["value"] });\n' +
      "__vite_ssr_exports__.value = __vite_ssr_import_0__.value + __vite_ssr_import_1__.value;",
  );
  server.code.set("/b.js", value("b"));
  server.code.set("/c.js", value("c"));
  server.delay.set("/b.js", null);
  const first = runner.import("/a.js");
  first.catch(() => {});
  for (let i = 0; typeof server.delay.get("/b.js") !== "function"; i++) {
    assert.ok(i < 1000, "the fetch of /b.js went out");
    await new Promise((r) => setTimeout(r, 1));
  }
  // /b.js is held back; Vite's runner would not ask for /c.js until /b.js
  // had run. The patched one asked for both as soon as /a.js arrived.
  for (let i = 0; !server.fetches.includes("/c.js"); i++) {
    assert.ok(i < 1000, "/c.js fetched while /b.js is still out");
    await new Promise((r) => setTimeout(r, 1));
  }
  assert.deepEqual(server.fetches, ["/a.js", "/b.js", "/c.js"]);
  server.delay.get("/b.js")();
  server.delay.delete("/b.js");
  assert.equal((await first).value, "bc");
  assert.deepEqual(server.fetches, ["/a.js", "/b.js", "/c.js"], "the evaluation's own imports joined the prefetches");
  await runner.close();
});

test("a runner whose text moved is handed over as it is", async () => {
  const { patch, phases } = patcher();
  const text = "function other() {}\n";
  assert.equal(patch(text), text);
  assert.deepEqual(phases, [
    "runner revalidation: as Vite's (the runner's text moved)",
    "runner static imports: as Vite's (the runner's text moved)",
  ]);
});

// The two groups apply on their own: a runner whose text moved from one
// group's anchors keeps the other group's patches.
test("a runner without the prefetch anchor keeps the revalidation patches", { skip }, async () => {
  const { patch, phases } = patcher();
  const runner = readFileSync(RUNNER, "utf8");
  const anchor = "\t\tlet { code, file } = fetchResult;\n";
  assert.ok(runner.includes(anchor));
  const out = patch(runner.replace(anchor, "\t\tconst { code, file } = fetchResult;\n"));
  assert.deepEqual(phases, [
    "runner revalidation: off until a hot update",
    "runner static imports: as Vite's (the runner's text moved)",
  ]);
  assert.ok(out.includes("__ojGeneration"), "the revalidation patches applied");
  assert.ok(!out.includes("__ojDep"), "no prefetch");
});

test("a runner without a revalidation anchor still prefetches", { skip }, async () => {
  const { patch, phases } = patcher();
  const runner = readFileSync(RUNNER, "utf8");
  const anchor = "was mistakenly invalidated during fetch phase.`);\n\t\t\treturn cachedModule;";
  assert.ok(runner.includes(anchor));
  const out = patch(
    runner.replace(anchor, "was mistakenly invalidated during fetch phase.`);\n\t\t\treturn cachedModule"),
  );
  assert.deepEqual(phases, [
    "runner revalidation: as Vite's (the runner's text moved)",
    "runner static imports: prefetched",
  ]);
  assert.ok(!out.includes("__ojGeneration"), "no revalidation patch");
  assert.ok(out.includes("__ojDep"), "the prefetch applied");
});
