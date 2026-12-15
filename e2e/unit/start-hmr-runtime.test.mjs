// SPDX-License-Identifier: MIT

import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import vm from "node:vm";
import { asset, repo } from "./harness.mjs";

// hmr-runtime.js as rolldown inlines it: rolldown's own `DevRuntime` (the
// store, the executor and the request helpers), which oj vendors beside its
// client since a Rust embedder supplies the whole HMR runtime, then oj's
// client, in a page's global scope. The page's `import()` of a pull goes to
// `urls`: a handler per url prefix, run with the runtime and the pull's
// query, which registers what the server's payload would. `log` records what
// the page says to the server and its console errors.
const vendoredRuntime = asset("start/rolldown-dev-runtime.js");

// rolldown's copy of the runtime, from the cargo registry at the version
// Cargo.lock pins; null when the registry does not hold it.
function rolldownRuntimeFile() {
  const lock = readFileSync(join(repo, "Cargo.lock"), "utf8");
  const version = /name = "rolldown_plugin_hmr"\nversion = "([^"]+)"/.exec(lock)?.[1];
  const home = process.env.CARGO_HOME || join(homedir(), ".cargo");
  const src = join(home, "registry", "src");
  for (const index of existsSync(src) ? readdirSync(src) : []) {
    const file = join(src, index, `rolldown_plugin_hmr-${version}`, "src/runtime/runtime-extra-dev-common.js");
    if (existsSync(file)) return file;
  }
  return null;
}

const registryRuntime = rolldownRuntimeFile();
const needsRegistry = {
  skip: registryRuntime || process.env.CI ? false : "rolldown_plugin_hmr is not in the cargo registry",
};

test("the vendored runtime is rolldown's at the version Cargo.lock pins", needsRegistry, () => {
  assert.ok(registryRuntime, "rolldown_plugin_hmr's runtime file is in the cargo registry");
  assert.equal(readFileSync(vendoredRuntime, "utf8"), readFileSync(registryRuntime, "utf8"));
});

function loadPage({ bus = {}, globals = {}, base = "" } = {}) {
  const common = readFileSync(vendoredRuntime, "utf8")
    .replaceAll("export class", "class")
    .replaceAll("import(/* @vite-ignore */", "__import(");
  const source = readFileSync(asset("start/hmr-runtime.js"), "utf8")
    .replaceAll("__OJ_DEV_BASE__", JSON.stringify(base))
    .replaceAll("import(/* @vite-ignore */", "__import(");
  const log = [];
  const urls = new Map();
  const page = {
    log,
    console: {
      debug() {},
      warn: (...m) => log.push("warn " + m.join(" ")),
      error: (...m) => log.push("error " + m.join(" ")),
    },
    location: { reload: () => log.push("location.reload"), pathname: "/" },
    setTimeout,
    clearTimeout,
    queueMicrotask,
    btoa: (s) => Buffer.from(s, "binary").toString("base64"),
    __toESM: (x) => x,
    __toCommonJS: (x) => x,
    __exportAll: () => {},
    __reExport: () => {},
    // Set by the entry's first import, before the runtime runs.
    __ojEngine: "engine",
    __ojStartHmr: { send: (msg) => (log.push(msg), true), post: (msg) => log.push(msg), ...bus },
    __import: async (url) => {
      const key = [...urls.keys()].find((k) => url.startsWith(k));
      if (!key) throw new TypeError("Failed to fetch dynamically imported module: " + url);
      log.push("fetch " + key);
      const query = url.slice(url.indexOf("?") + 1);
      return urls.get(key)(page.__rolldown_runtime__, query);
    },
    ...globals,
  };
  page.globalThis = page;
  vm.createContext(page);
  vm.runInContext(`${common}\n${source}`, page);
  return { runtime: page.__rolldown_runtime__, log, urls, page };
}

const PATCH = "/@oj-start/hmr/patch.js";
const params = (query) => new URLSearchParams(query);
const nonceOf = (query) => Number(params(query).get("n"));
const settle = (runtime) => runtime.hmr.queue;
const tick = () => new Promise((r) => setTimeout(r, 0));
const said = (log) => log.map((l) => (typeof l === "string" ? l : l.type));

// A page on the full build of `app -> a`, `app -> b`, with the rows the
// entry chunk registers (numbers and the engine's epoch), `app` the entry;
// every module ran. `ran` records each run of a module from a factory.
function bootedPage(options = {}) {
  const page = loadPage(options);
  const { runtime } = page;
  runtime.registerGraph({
    ids: ["app", "a", "b"],
    localCount: 3,
    edges: [[1, 2], [], []],
    nums: [0, 1, 2],
    epoch: 7,
    entries: [0],
  });
  runtime.registerModule("app");
  runtime.registerModule("a", { exports: { v: 1 } });
  runtime.registerModule("b", { exports: { v: 1 } });
  // The document says which output it loaded.
  runtime.setOutputGeneration(0);
  page.ran = [];
  // What the server's payload for an edit of `a` registers, for a page that
  // accepts `a` in `app`: rows and factories of the update's modules.
  page.payload = (runtime, query, gen = 1) => {
    const scope = runtime.beginPayload(gen, nonceOf(query));
    scope.registerGraph({ ids: ["app", "a", "b"], localCount: 2, edges: [[1, 2], []], nums: [0, 1, 2] });
    scope.registerFactory("a", (id) => {
      runtime.registerModule(id, { exports: { v: gen + 1 } });
      page.ran.push(`a v${gen + 1}`);
    });
    scope.registerFactory("app", (id) => {
      runtime.registerModule(id);
      runtime.initModule("a");
      runtime.initModule("b");
      runtime.createModuleHotContext(id).accept();
      page.ran.push("app");
    });
  };
  return page;
}

test("the runtime's id starts with the tag of the engine that made its bundle", () => {
  assert.match(loadPage().runtime.clientId, /^engine\.[0-9a-z]+$/);
});

test("a re-run module's hot.on listeners replace its old ones, as Vite's HMRContext", async () => {
  const { runtime } = loadPage();
  const calls = [];
  const first = runtime.hooks.createModuleHotContext("src/a.tsx");
  first.on("vite:beforeUpdate", () => calls.push("first"));
  const other = runtime.hooks.createModuleHotContext("src/b.tsx");
  other.on("vite:beforeUpdate", () => calls.push("other"));

  // The update re-runs src/a.tsx: a new context, the same listener again.
  const second = runtime.hooks.createModuleHotContext("src/a.tsx");
  const again = () => calls.push("second");
  second.on("vite:beforeUpdate", again);
  await runtime.hmr.notify("vite:beforeUpdate", {});
  assert.deepEqual(calls.sort(), ["other", "second"]);

  // off() drops it from both the event's list and the module's own.
  calls.length = 0;
  second.off("vite:beforeUpdate", again);
  runtime.hooks.createModuleHotContext("src/a.tsx");
  await runtime.hmr.notify("vite:beforeUpdate", {});
  assert.deepEqual(calls, ["other"]);
});

test("a push walks to the boundary, pulls what the page lacks as it describes itself, and re-runs the update", async () => {
  const page = bootedPage();
  const { runtime, log, urls, ran } = page;
  // One hot context per run of a module, as the module's code makes it.
  const app = runtime.createModuleHotContext("app");
  app.accept();
  app.on("vite:beforeUpdate", (p) => log.push("beforeUpdate " + p.updates.map((u) => u.path).join(",")));
  // On a module the update leaves alone: a re-run module's own listeners
  // go with its old context, as under Vite.
  runtime.createModuleHotContext("b").on("vite:afterUpdate", () => log.push("afterUpdate"));
  const queries = [];
  // The server renders at its generation: the push's.
  let gen = 1;
  urls.set(PATCH, (runtime, query) => {
    queries.push(query);
    page.payload(runtime, query, gen);
  });

  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1, change: 1 });
  await settle(runtime);

  // One pull, describing the page: the engine's epoch, the generation
  // the push raised it to, the update (`a` and its boundary `app`) and
  // what else ran.
  assert.equal(queries.length, 1, JSON.stringify(log));
  const have = params(queries[0]);
  assert.equal(have.get("s"), "7");
  assert.equal(have.get("g"), "1");
  assert.ok(have.get("u"), "the update set");
  assert.ok(have.get("e"), "the modules that ran");
  assert.ok(have.get("n"), "a nonce");
  assert.ok(queries[0].includes("&oj_c=engine."), queries[0]);
  // The update re-ran: `a` from its new factory, then the boundary, which
  // ran `a` again from the module cache (once) and left `b` alone.
  assert.deepEqual(ran, ["a v2", "app"]);
  assert.equal(runtime.loadExports("a").v, 2);
  assert.deepEqual(
    said(log).filter((l) => !l.startsWith("fetch")),
    ["beforeUpdate app", "afterUpdate"],
  );
  assert.equal(runtime.appliedGen, 1);
  assert.equal(runtime.knownGen, 1);

  // The same edit again: the page holds `app`'s factory still, so the pull
  // names it among the factories it holds, and only `a` is carried.
  const before = queries.length;
  gen = 2;
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 2, seq: 2, change: 2 });
  await settle(runtime);
  assert.equal(queries.length, before + 1);
  assert.equal(params(queries[before]).get("g"), "2");
  assert.ok(params(queries[before]).get("f"), "the factories it holds");
  assert.equal(runtime.loadExports("a").v, 3);
});

test("a push the page can run from the factories it holds pulls nothing", async () => {
  const page = bootedPage();
  const { runtime, urls, ran } = page;
  runtime.createModuleHotContext("app").accept();
  let pulls = 0;
  urls.set(PATCH, (runtime, query) => (pulls++, page.payload(runtime, query)));
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1 });
  await settle(runtime);
  assert.equal(pulls, 1);
  // A push that changes `app` alone, whose factory the page kept: no pull.
  runtime.ojApply({ changedIds: ["app"], staleIds: [], gen: 2, seq: 2 });
  await settle(runtime);
  assert.equal(pulls, 1, "the page had the code to run the update");
  assert.deepEqual(ran, ["a v2", "app", "app"]);
});

test("a push the walk finds nothing to run for still marks the stale code, and applies", async () => {
  const { runtime, urls, log } = bootedPage();
  urls.set(PATCH, () => assert.fail("a page that ran none of the changed modules pulls nothing"));
  // `c` never ran here: nothing walks, nothing pulls.
  runtime.registerGraph({ ids: ["c"], localCount: 1, edges: [[]], nums: [3] });
  runtime.ojApply({ changedIds: ["c"], staleIds: ["c"], gen: 1, seq: 1 });
  await settle(runtime);
  assert.deepEqual(said(log), []);
  assert.equal(runtime.appliedGen, 1);
});

test("a push out of sequence asks the server for a reload", async () => {
  const { runtime, log } = bootedPage();
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 2, seq: 2 });
  await settle(runtime);
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    { type: "oj:reload-needed", reason: "update sequence gap (expected 1, got 2)" },
  ]);
  // Asked once, whatever comes after.
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 3, seq: 3 });
  await settle(runtime);
  assert.equal(log.length, 1);
});

test("a new socket numbers the server's pushes from one again", async () => {
  const page = bootedPage();
  const { runtime, urls, log } = page;
  runtime.createModuleHotContext("app").accept();
  let gen = 1;
  urls.set(PATCH, (runtime, query) => page.payload(runtime, query, gen));
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1 });
  await settle(runtime);
  // The page's socket was replaced (live-reload.js): the server counts the
  // pushes of the new one from one.
  runtime.hmr.socketOpened();
  gen = 2;
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 2, seq: 1 });
  await settle(runtime);
  assert.equal(runtime.loadExports("a").v, 3);
  assert.deepEqual(
    said(log).filter((l) => !l.startsWith("fetch")),
    [],
  );
});

test("a lazy import() a listener of the update awaits does not wait for that update", async () => {
  const page = bootedPage();
  const { runtime, urls, ran, log } = page;
  runtime.createModuleHotContext("app").accept();
  // `app` imports `a` and `b`, and `about` lazily.
  runtime.registerGraph({
    ids: ["app", "a", "b", "about"],
    localCount: 1,
    edges: [[1, 2]],
    dynamicEdges: { 0: [3] },
    nums: [0, 1, 2, 9],
  });
  urls.set(PATCH, (runtime, query) => {
    if (!params(query).get("l")) return page.payload(runtime, query, 1);
    // The route's pull, made during the update of generation 1: an edit of
    // `b` (generation 2) reached the engine meanwhile, and the payload
    // brings its catch-up, which cannot apply before the update ends.
    const scope = runtime.beginPayload(2, nonceOf(query));
    scope.catchUp([{ gen: 2, changedIds: ["b"], staleIds: ["b"] }]);
    scope.registerGraph({ ids: ["app", "b", "about"], localCount: 3, edges: [[1], [], []], nums: [0, 2, 9] });
    scope.registerFactory("b", (id) => {
      runtime.registerModule(id, { exports: { v: 2 } });
      ran.push("b v2");
    });
    scope.registerFactory("about", (id) => {
      runtime.registerModule(id, { exports: { ok: true } });
      ran.push("about");
    });
  });
  let about;
  runtime.createModuleHotContext("b").on("vite:beforeUpdate", async () => {
    about = await runtime.requestLazy("about");
  });
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1 });
  const late = new Promise((_, reject) => setTimeout(() => reject(new Error("the update never ended")), 2000));
  await Promise.race([settle(runtime), late]);
  assert.equal(about?.ok, true, "the import settled while the update waited for its listener");
  assert.ok(ran.includes("a v2") && ran.includes("about"), ran.join());
  assert.ok(!log.some((l) => l && l.type === "oj:reload-needed"), JSON.stringify(log));
});

test("an update no boundary accepts reloads: the entry would run again", async () => {
  const { runtime, log, urls } = bootedPage();
  urls.set(PATCH, () => assert.fail("a reload needs no pull"));
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1 });
  await settle(runtime);
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    { type: "oj:reload-needed", reason: "no hmr boundary found for module app" },
  ]);
});

test("a reload from beforeApply (an overlay up before the first update) skips the apply", async () => {
  const page = bootedPage({ bus: { beforeApply: () => "reload" } });
  const { runtime, urls, ran, log } = page;
  runtime.createModuleHotContext("app").accept();
  urls.set(PATCH, (runtime, query) => page.payload(runtime, query));
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1 });
  await settle(runtime);
  assert.deepEqual(ran, [], "nothing re-ran");
  assert.deepEqual(said(log), ["fetch " + PATCH], "the code was pulled, and no second reload asked for");
});

test("the server's reload answer reloads the page, and no later pull is made", async () => {
  const page = bootedPage();
  const { runtime, urls, log } = page;
  runtime.createModuleHotContext("app").accept();
  urls.set(PATCH, (runtime) => runtime.reloadNeeded("the epoch does not match"));
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1 });
  await settle(runtime);
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    "fetch " + PATCH,
    { type: "oj:reload-needed", reason: "the epoch does not match" },
  ]);
  // A route the page never ran: the pull it would make is refused.
  runtime.registerGraph({ ids: ["app", "about"], localCount: 1, edges: [[]], dynamicEdges: { 0: [1] }, nums: [0, 9] });
  await assert.rejects(runtime.requestLazy("about"), /needs a full reload/);
});

test("hot.invalidate notifies vite:invalidate and re-runs the importers in place", async () => {
  const page = bootedPage();
  const { runtime, urls, ran, log } = page;
  runtime.createModuleHotContext("app").accept();
  const events = [];
  runtime.hooks.createModuleHotContext("b").on("vite:invalidate", (p) => events.push(p));
  urls.set(PATCH, (runtime, query) => {
    // The importers of `a` the page holds no factory for: `app`.
    assert.ok(params(query).get("u"), "the importers as the update");
    page.payload(runtime, query, 0);
  });
  runtime.hooks.createModuleHotContext("a").invalidate("stale state");
  await settle(runtime);
  assert.deepEqual(JSON.parse(JSON.stringify(events)), [
    { path: "a", message: "stale state", firstInvalidatedBy: "a" },
  ]);
  assert.deepEqual(ran, ["app"], "the importer re-ran, `a` kept its exports");
  assert.ok(!log.some((l) => l?.type === "oj:reload-needed"), JSON.stringify(log));
});

test("an invalidation that comes back to the module that invalidated reloads, as Vite's does", async () => {
  const { runtime, log } = loadPage();
  // `a` imports `app` imports `a`: a cycle, `app` accepting nothing.
  runtime.registerGraph({
    ids: ["app", "a"],
    localCount: 2,
    edges: [[1], [0]],
    nums: [0, 1],
    epoch: 7,
    entries: [0],
  });
  runtime.registerModule("app");
  runtime.registerModule("a");
  runtime.hooks.createModuleHotContext("a").invalidate();
  await settle(runtime);
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    {
      type: "oj:reload-needed",
      reason: "update propagated back to a, which called import.meta.hot.invalidate()",
    },
  ]);
});

test("an update that throws is logged and the page keeps running, as Vite's warnFailedUpdate", async () => {
  const page = bootedPage();
  const { runtime, urls, log } = page;
  runtime.createModuleHotContext("app").accept();
  urls.set(PATCH, (runtime, query) => {
    const scope = runtime.beginPayload(1, nonceOf(query));
    scope.registerGraph({ ids: ["app", "a", "b"], localCount: 2, edges: [[1, 2], []], nums: [0, 1, 2] });
    scope.registerFactory("a", (id) => {
      runtime.registerModule(id);
      throw new Error("a threw");
    });
    scope.registerFactory("app", (id) => (runtime.registerModule(id), runtime.initModule("a")));
  });
  runtime.ojApply({ changedIds: ["a"], staleIds: ["a"], gen: 1, seq: 1 });
  await settle(runtime);
  assert.ok(
    log.some((l) => typeof l === "string" && l.startsWith("error") && l.includes("a threw")),
    JSON.stringify(log),
  );
  assert.ok(
    log.some((l) => typeof l === "string" && l.includes("Failed to reload")),
    JSON.stringify(log),
  );
  assert.ok(!log.some((l) => l?.type === "oj:reload-needed"));
});

test("hot.send posts a custom event for the dev server's ws listeners", () => {
  const { runtime, log } = loadPage();
  runtime.hooks.createModuleHotContext("src/a.tsx").send("app:ping", { n: 1 });
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [{ type: "custom", event: "app:ping", data: { n: 1 } }]);
});

// The pull names the run of the dev server that rendered the document
// (its stamp, once live-reload.js said it), the page's id, and a lazy
// root by id as well as by number, for a dev server that runs no engine.
test("a pull's url carries the document's stamp, the page's id and the lazy roots by id", () => {
  const { runtime } = loadPage({ base: "/app" });
  const unnamed = runtime.patchUrl("s=7&n=1");
  assert.ok(unnamed.startsWith("/app/@oj-start/hmr/patch.js?s=7&n=1&oj_c=engine."), unnamed);
  assert.ok(!unnamed.includes("oj_s="), "no stamp before live-reload.js ran");
  runtime.registerGraph({
    ids: ["app", "about"],
    localCount: 1,
    edges: [[]],
    dynamicEdges: { 0: [1] },
    nums: [0, 9],
    epoch: 7,
  });
  const named = loadPage({ base: "/app", bus: { stamp: "1f-3" } }).runtime.patchUrl("s=7&n=2");
  assert.ok(named.includes("&oj_s=1f-3&oj_c=engine."), named);
  const query = runtime.encodeHave(new Set(), new Set(["about"]), 5);
  assert.ok(query.includes("&l=") && query.endsWith("&n=5&oj_l=about"), query);
  assert.equal(runtime.encodeHave(new Set(["app"]), new Set(), 6).includes("oj_l="), false);
  assert.equal(runtime.haveUrl(), "/app/@oj-start/hmr/have");
});

test("the page starts counting updates at the generation its document names", () => {
  const meta = { getAttribute: () => "4" };
  const { runtime } = loadPage({
    globals: {
      document: { readyState: "complete", querySelector: (sel) => (sel.includes("oj-start-generation") ? meta : null) },
    },
  });
  assert.equal(runtime.knownGen, 4);
  assert.equal(runtime.appliedGen, 4);
  assert.equal(loadPage().runtime.knownGen, -1, "unknown without the meta: the server fills it in");
});

test("a lazy import() pulls the route as a lazy root, and settles once a module with top-level await finished", async () => {
  const page = bootedPage();
  const { runtime, urls, log } = page;
  // The entry's rows numbered the import() target too.
  runtime.registerGraph({
    ids: ["app", "about"],
    localCount: 1,
    edges: [[]],
    dynamicEdges: { 0: [1] },
    nums: [0, 9],
  });
  let finish;
  urls.set(PATCH, (runtime, query) => {
    assert.ok(params(query).get("l"), "the lazy root by number");
    assert.equal(params(query).get("oj_l"), "about");
    const scope = runtime.beginPayload(0, nonceOf(query));
    scope.registerGraph({ ids: ["about", "a"], localCount: 1, edges: [[1]], nums: [9, 1] });
    scope.registerFactory("about", async (id) => {
      const exports = {};
      runtime.registerModule(id, { exports });
      await new Promise((r) => (finish = r));
      exports.done = true;
    });
  });
  let settled = false;
  const imported = runtime.requestLazy("about").then((m) => ((settled = true), m));
  await tick();
  await tick();
  assert.equal(settled, false, "the import settled before the module finished evaluating");
  finish();
  assert.deepEqual(await imported, { done: true });
  assert.deepEqual(said(log), ["fetch " + PATCH]);
  // Once run, the next import() asks nothing.
  await runtime.requestLazy("about");
  assert.equal(log.length, 1);

  urls.set(PATCH, (runtime, query) => {
    const scope = runtime.beginPayload(0, nonceOf(query));
    scope.registerGraph({ ids: ["throws"], localCount: 1, edges: [[]], nums: [10] });
    scope.registerFactory("throws", async (id) => {
      runtime.registerModule(id, { exports: {} });
      await null;
      throw new Error("tla threw");
    });
  });
  runtime.registerGraph({
    ids: ["app", "throws"],
    localCount: 1,
    edges: [[]],
    dynamicEdges: { 0: [1] },
    nums: [0, 10],
  });
  await assert.rejects(runtime.requestLazy("throws"), /tla threw/);
  await assert.rejects(runtime.requestLazy("throws"), /tla threw/, "as a module that threw stays failed");
});

test("a lazy import() applies the catch-up its pull brought before the module runs", async () => {
  const page = bootedPage();
  const { runtime, urls, ran } = page;
  runtime.createModuleHotContext("app").accept();
  runtime.registerGraph({ ids: ["app", "about"], localCount: 1, edges: [[]], dynamicEdges: { 0: [1] }, nums: [0, 9] });
  // The edit of `a` (generation 1) reached the engine, its push not this
  // page yet: the pull for the route is answered with the catch-up, and the
  // route reads what the edit made of `a`.
  urls.set(PATCH, (runtime, query) => {
    const scope = runtime.beginPayload(1, nonceOf(query));
    if (params(query).get("l")) scope.catchUp([{ gen: 1, changedIds: ["a"], staleIds: ["a"] }]);
    scope.registerGraph({ ids: ["app", "a", "about"], localCount: 3, edges: [[1], [], [1]], nums: [0, 1, 9] });
    scope.registerFactory("a", (id) => {
      runtime.registerModule(id, { exports: { v: 2 } });
      ran.push("a v2");
    });
    scope.registerFactory("app", (id) => {
      runtime.registerModule(id);
      runtime.initModule("a");
      runtime.createModuleHotContext(id).accept();
      ran.push("app");
    });
    scope.registerFactory("about", (id) => {
      runtime.registerModule(id, { exports: { saw: runtime.initModule("a").v } });
      ran.push("about");
    });
  });
  const about = await runtime.requestLazy("about");
  assert.equal(about.saw, 2, "the route ran against the module from before the edit it was compiled against");
  assert.deepEqual(ran, ["a v2", "app", "about"]);
});

// Under Vite a module is a request the server answers as the file is now:
// a page cannot be left without one. Here it can (an update that left a
// module out), and nothing it holds can be trusted to run on.
const storageOf = (map = new Map()) => ({
  getItem: (k) => (map.has(k) ? map.get(k) : null),
  setItem: (k, v) => map.set(k, String(v)),
});

test("a module the page has no factory for reloads the page, and still throws to its caller", () => {
  const { runtime, log } = loadPage({ globals: { sessionStorage: storageOf() } });
  assert.throws(() => runtime.initModule("src/gone.ts"), /No factory registered for module src\/gone\.ts/);
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    { type: "oj:reload-needed", reason: "no factory for module src/gone.ts" },
  ]);
  // Asked once, however many modules find it missing.
  assert.throws(() => runtime.initModule("src/gone.ts"));
  assert.equal(log.length, 1);
});

test("a module still missing right after the reload it asked for is not reloaded for again", () => {
  const storage = storageOf();
  const clock = { now: 1000 };
  const load = () => loadPage({ globals: { sessionStorage: storage, Date: { now: () => clock.now } } });
  const asked = (log) => log.filter((l) => l.type === "oj:reload-needed").length;
  const first = load();
  assert.throws(() => first.runtime.initModule("src/gone.ts"));
  assert.equal(asked(first.log), 1);
  // The document the reload brought, missing it again: the output lacks it.
  clock.now += 2000;
  const second = load();
  assert.throws(() => second.runtime.initModule("src/gone.ts"), /No factory registered/);
  assert.equal(asked(second.log), 0, "a reload loop");
  assert.deepEqual(second.log, ["warn [oj] no factory for module src/gone.ts, and reloading did not bring it"]);
  // Another module is another matter, and so is the same one much later.
  assert.throws(() => second.runtime.initModule("src/other.ts"));
  assert.equal(asked(second.log), 1);
  clock.now += 60000;
  const third = load();
  assert.throws(() => third.runtime.initModule("src/gone.ts"));
  assert.equal(asked(third.log), 1);
});
