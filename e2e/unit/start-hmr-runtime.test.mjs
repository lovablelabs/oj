// SPDX-License-Identifier: MIT

import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import vm from "node:vm";
import { asset, repo } from "./harness.mjs";

// hmr-runtime.js as rolldown inlines it: after its DevRuntime (stubbed here,
// a store with no HMR decisions over a fixed module graph) in a page's global
// scope. `log` records what the page says to the server and its console errors.
const GRAPH = { "src/app.tsx": [], "src/a.tsx": ["src/app.tsx"] };
const STUB = `class DevRuntime {
  constructor(id) { this.clientId = id; }
  isExecuted(id) { return id in GRAPH; }
  getImporters(id) { return GRAPH[id] || []; }
  hasFactory(id) { return id in GRAPH && !NO_FACTORY.has(id); }
  removeModuleCache(id) { this.hooks.onModuleCacheRemoval(id); }
  initModule(id) {
    // rolldown's MissingFactoryError.
    if (MISSING.has(id)) throw Object.assign(new Error("No factory registered for module " + id), { id });
    log.push("run " + id);
  }
  loadExports() { return {}; }
}`;

function loadRuntime(source = readFileSync(asset("start/hmr-runtime.js"), "utf8"), bus = {}) {
  const log = [];
  const page = {
    GRAPH,
    // Modules of the page's first bundle: executed, with no factory.
    NO_FACTORY: new Set(bus.noFactory ?? []),
    // Modules the runtime throws for when asked to run them.
    MISSING: new Set(bus.missing ?? []),
    ...(bus.storage ? { sessionStorage: bus.storage } : {}),
    Date: bus.clock ? { now: () => bus.clock.now } : Date,
    // The page's timers, run by the test.
    setTimeout: (fn) => (bus.timers ?? []).push(fn),
    log,
    // Set by the entry's first import, before the runtime runs.
    __ojEngine: "engine",
    console: {
      debug() {},
      warn: (...m) => log.push("warn " + m.join(" ")),
      error: (...m) => log.push("error " + m.join(" ")),
    },
    location: { reload: () => log.push("location.reload") },
    document: { querySelectorAll: () => [] },
    __ojStartHmr: {
      send: (msg) => (log.push(msg), true),
      post: (msg) => log.push(msg),
      ...bus,
    },
  };
  page.globalThis = page;
  vm.createContext(page);
  vm.runInContext(`${STUB}\n${source}`, page);
  const runtime = page.__rolldown_runtime__;
  runtime.log = log;
  return runtime;
}

const settle = (runtime) => runtime.hmr.queue;

test("the runtime's id starts with the tag of the engine that made its bundle", () => {
  assert.match(loadRuntime().clientId, /^engine\.[0-9a-z]+$/);
});

test("a re-run module's hot.on listeners replace its old ones, as Vite's HMRContext", async () => {
  const runtime = loadRuntime();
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

test("vite:beforeUpdate fires before the patch is imported, as Vite's bundled dev client", async () => {
  const runtime = loadRuntime();
  const app = runtime.hooks.createModuleHotContext("src/app.tsx");
  app.accept();
  app.on("vite:beforeUpdate", (p) => runtime.log.push("beforeUpdate " + p.updates[0].path));
  // The vm has no module loader, so the patch import fails: the listener ran first.
  runtime.ojApply({ url: "/@oj-start/hmr/hmr_patch_0.js", seq: 1, changedIds: ["src/a.tsx"] });
  await settle(runtime);
  assert.deepEqual(
    runtime.log.map((l) => (typeof l === "string" ? l : l.type)),
    ["beforeUpdate src/app.tsx", "oj:reload-needed"],
  );
});

test("a reload from beforeApply (an overlay up before the first update) skips the patch", async () => {
  const runtime = loadRuntime(undefined, { beforeApply: () => "reload" });
  runtime.hooks.createModuleHotContext("src/app.tsx").accept();
  runtime.ojApply({ url: "/@oj-start/hmr/hmr_patch_0.js", seq: 1, changedIds: ["src/a.tsx"] });
  await settle(runtime);
  assert.deepEqual(runtime.log, [], "no import, no second reload request");
});

test("hot.invalidate notifies vite:invalidate and re-runs the importers in place", async () => {
  const runtime = loadRuntime();
  const app = runtime.hooks.createModuleHotContext("src/app.tsx");
  app.accept();
  const events = [];
  app.on("vite:invalidate", (p) => events.push(["invalidate", { ...p }]));
  app.on("vite:beforeUpdate", (p) => events.push(["before", p.updates[0]]));
  app.on("vite:afterUpdate", (p) => events.push(["after", p.updates[0].path]));
  runtime.hooks.createModuleHotContext("src/a.tsx").invalidate("exports changed");
  await settle(runtime);
  assert.deepEqual(events[0], [
    "invalidate",
    { path: "src/a.tsx", message: "exports changed", firstInvalidatedBy: "src/a.tsx" },
  ]);
  assert.equal(events[1][0], "before");
  assert.equal(events[1][1].path, "src/app.tsx");
  assert.equal(events[1][1].firstInvalidatedBy, "src/a.tsx");
  assert.equal(events[1][1].isWithinCircularImport, false);
  assert.deepEqual(events[2], ["after", "src/app.tsx"]);
  assert.deepEqual(runtime.log, ["run src/app.tsx"], "re-run in place, no reload");
});

// A component file with an export Fast Refresh cannot take (a helper beside
// the components) invalidates itself on every edit. It is also one of its own
// importers: the refresh wrapper imports the module to compare its exports.
test("hot.invalidate leaves the module's import of itself out of its importers, as Vite's server", async () => {
  const importers = GRAPH["src/a.tsx"];
  GRAPH["src/a.tsx"] = ["src/a.tsx", ...importers];
  try {
    const runtime = loadRuntime();
    runtime.hooks.createModuleHotContext("src/app.tsx").accept();
    const self = runtime.hooks.createModuleHotContext("src/a.tsx");
    self.accept();
    self.invalidate("export is incompatible");
    await settle(runtime);
    assert.deepEqual(runtime.log, ["run src/app.tsx"], "the importer re-ran in place, no reload");
  } finally {
    GRAPH["src/a.tsx"] = importers;
  }
});

// The page runs a module again from its factory, and has none for a module of
// its first bundle. Vite's client hands an invalidation to its server, which
// answers with an update for the importers (server/environment.ts).
test("hot.invalidate asks the server for an importer the page has no factory for", async () => {
  const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"] });
  runtime.hooks.createModuleHotContext("src/app.tsx").accept();
  runtime.hooks.createModuleHotContext("src/a.tsx").invalidate("export is incompatible");
  await settle(runtime);
  // Through JSON: the message is an object of the page's realm.
  assert.deepEqual(JSON.parse(JSON.stringify(runtime.log)), [
    { type: "oj:invalidate", path: "src/a.tsx", modules: ["src/app.tsx"] },
  ]);
});

// Vite reloads when the importers cannot take the update. The server's may
// never come: the importer on disk does not compile, or the bundler has no
// module under the name the page gave.
test("a page that asked for an importer reloads when no update comes for it", async () => {
  const timers = [];
  const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"], timers });
  runtime.hooks.createModuleHotContext("src/app.tsx").accept();
  runtime.hooks.createModuleHotContext("src/a.tsx").invalidate();
  await settle(runtime);
  assert.equal(timers.length, 1);
  // Another edit's update first: the page is still asking.
  runtime.ojApply({ url: "/@oj-start/hmr/hmr_patch_0.js", seq: 1, changedIds: ["src/other.tsx"] });
  await settle(runtime);
  assert.ok(runtime.hmr.resent, "still waiting for its answer");
  timers[0]();
  assert.equal(runtime.hmr.resent, undefined);
  const last = runtime.log.at(-1);
  assert.equal(last.type, "oj:reload-needed");
  assert.match(last.reason, /sent no update for src\/app\.tsx/);
});

test("a page whose importer arrived does not reload when its wait ends", async () => {
  const timers = [];
  const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"], timers });
  runtime.hooks.createModuleHotContext("src/app.tsx").accept();
  runtime.hooks.createModuleHotContext("src/a.tsx").invalidate();
  await settle(runtime);
  runtime.hmr.resent = undefined; // answered
  const before = runtime.log.length;
  timers[0]();
  assert.equal(runtime.log.length, before, "nothing asked of the server");
});

// The bundler sends the importer and an edit made meanwhile as one update,
// and the page takes the updates waiting for it together: the answer is in
// there, and the wait is over.
test("an answer that comes with another edit ends the wait, and both re-run", async () => {
  GRAPH["src/other.tsx"] = [];
  try {
    const timers = [];
    const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"], timers });
    const app = runtime.hooks.createModuleHotContext("src/app.tsx");
    app.accept();
    runtime.hooks.createModuleHotContext("src/other.tsx").accept();
    const announced = [];
    app.on("vite:beforeUpdate", (p) => announced.push(...p.updates.map((u) => `${u.path} by ${u.firstInvalidatedBy}`)));
    runtime.hooks.createModuleHotContext("src/a.tsx").invalidate();
    await settle(runtime);
    runtime.ojApply({
      url: "/@oj-start/hmr/hmr_patch_0.js",
      seq: 1,
      changedIds: ["src/other.tsx", "src/app.tsx"],
    });
    await settle(runtime);
    assert.equal(runtime.hmr.resent, undefined, "answered");
    // Who invalidated is named on the importer's entry alone, as on each
    // entry of Vite's update payload.
    assert.deepEqual(announced.sort(), ["src/app.tsx by src/a.tsx", "src/other.tsx by undefined"]);
    const before = runtime.log.length;
    timers[0]();
    assert.equal(runtime.log.length, before, "no reload when the wait ends");
  } finally {
    delete GRAPH["src/other.tsx"];
  }
});

// The module that invalidated, edited again while the page waits: an edit
// like any other, not the invalidation come back to where it started.
test("an edit to the module that invalidated, sent with the answer, is no circular invalidation", async () => {
  const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"] });
  const app = runtime.hooks.createModuleHotContext("src/app.tsx");
  app.accept();
  const self = runtime.hooks.createModuleHotContext("src/a.tsx");
  self.accept();
  const announced = [];
  app.on("vite:beforeUpdate", (p) => announced.push(...p.updates.map((u) => u.path)));
  self.invalidate();
  await settle(runtime);
  runtime.ojApply({ url: "/@oj-start/hmr/hmr_patch_0.js", seq: 1, changedIds: ["src/app.tsx", "src/a.tsx"] });
  await settle(runtime);
  assert.deepEqual(announced.sort(), ["src/a.tsx", "src/app.tsx"]);
  assert.ok(!runtime.log.some((l) => /propagated back/.test(l.reason ?? "")), JSON.stringify(runtime.log));
});

test("hot.invalidate reloads when the server cannot be asked for the importer", async () => {
  const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"], send: () => false });
  runtime.hooks.createModuleHotContext("src/app.tsx").accept();
  runtime.hooks.createModuleHotContext("src/a.tsx").invalidate();
  await settle(runtime);
  assert.deepEqual(runtime.log, ["location.reload"]);
});

// A provider in the page's first bundle and a consumer in a lazy chunk both
// import the module that invalidated: run apart, they would hold two copies
// of what the module exports.
test("the update sent for an invalidation re-runs every importer, not only the ones sent", async () => {
  GRAPH["src/b.tsx"] = [];
  const importers = GRAPH["src/a.tsx"];
  GRAPH["src/a.tsx"] = ["src/app.tsx", "src/b.tsx"];
  try {
    const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"] });
    const app = runtime.hooks.createModuleHotContext("src/app.tsx");
    app.accept();
    runtime.hooks.createModuleHotContext("src/b.tsx").accept();
    const announced = [];
    app.on("vite:beforeUpdate", (p) => announced.push(...p.updates.map((u) => `${u.path} by ${u.firstInvalidatedBy}`)));
    runtime.hooks.createModuleHotContext("src/a.tsx").invalidate();
    await settle(runtime);
    assert.deepEqual(announced, [], "nothing runs until the server has sent the importer");
    runtime.ojApply({ url: "/@oj-start/hmr/hmr_patch_0.js", seq: 1, changedIds: ["src/app.tsx"] });
    await settle(runtime);
    assert.deepEqual(announced.sort(), ["src/app.tsx by src/a.tsx", "src/b.tsx by src/a.tsx"]);
  } finally {
    GRAPH["src/a.tsx"] = importers;
    delete GRAPH["src/b.tsx"];
  }
});

// The update the server sends for an invalidation carries who invalidated:
// one that walks back to that module reloads, as Vite's server reloads for a
// circular invalidation ('circular import invalidate').
test("the update sent for an invalidation reloads when it comes back to the module that invalidated", async () => {
  const graph = { ...GRAPH };
  // src/a.tsx imports src/app.tsx too: a loop.
  GRAPH["src/app.tsx"] = ["src/a.tsx"];
  try {
    const runtime = loadRuntime(undefined, { noFactory: ["src/app.tsx"] });
    runtime.hooks.createModuleHotContext("src/a.tsx").accept();
    runtime.hmr.resent = { id: "src/a.tsx", by: "src/a.tsx", ids: new Set(["src/app.tsx"]) };
    runtime.ojApply({ url: "/@oj-start/hmr/hmr_patch_0.js", seq: 1, changedIds: ["src/app.tsx"] });
    await settle(runtime);
    assert.deepEqual(
      runtime.log.map((l) => (typeof l === "string" ? l : l.type)),
      ["oj:reload-needed"],
    );
    assert.match(runtime.log[0].reason, /propagated back to src\/a\.tsx/);
    assert.equal(runtime.hmr.resent, undefined, "taken once");
  } finally {
    GRAPH["src/app.tsx"] = graph["src/app.tsx"];
  }
});

test("an update that throws is logged and the page keeps running, as Vite's warnFailedUpdate", async () => {
  const runtime = loadRuntime();
  runtime.hooks.createModuleHotContext("src/app.tsx").accept(() => {
    throw new Error("accept handler broke");
  });
  runtime.hooks.createModuleHotContext("src/a.tsx").invalidate();
  await settle(runtime);
  assert.ok(runtime.log.some((l) => typeof l === "string" && l.includes("accept handler broke")));
  assert.ok(runtime.log.some((l) => typeof l === "string" && l.includes("Failed to reload src/a.tsx")));
  assert.ok(!runtime.log.some((l) => l === "location.reload" || l.type === "oj:reload-needed"));
});

test("hot.send posts a custom event for the dev server's ws listeners", () => {
  const runtime = loadRuntime();
  runtime.hooks.createModuleHotContext("src/a.tsx").send("app:ping", { n: 1 });
  assert.deepEqual(JSON.parse(JSON.stringify(runtime.log)), [{ type: "custom", event: "app:ping", data: { n: 1 } }]);
});

// The page's `import()` of a module asks the dev server for it by id
// (rolldown's `requestLazy`, which keeps the request per module and hands
// each caller a promise derived from it).
const LAZY_STUB = `class DevRuntime {
  constructor(id) { this.clientId = id; this.moduleCache = new Map(); this.factories = new Map(); this.lazyRequests = new Map(); }
  registerFactory(id, fn) { this.factories.set(id, fn); }
  hasFactory(id) { return this.factories.has(id); }
  removeModuleCache(id) { this.moduleCache.delete(id); this.lazyRequests.delete(id); }
  initModule(id) { if (!this.moduleCache.has(id)) this.factories.get(id)(id); return this.moduleCache.get(id); }
  requestLazy(id, proxy) {
    let pending = this.lazyRequests.get(id);
    if (!pending) {
      pending = Promise.resolve().then(() => this.loadLazyChunk(proxy)).then(() => this.initModule(id));
      this.lazyRequests.set(id, pending);
    }
    return pending.then((exports) => exports);
  }
}`;

// `bus` is the page's own `__ojStartHmr` (what live-reload.js adds to it
// later, a test adds to `bus`); `globals` are further globals of the page.
function lazyRuntime(bus = {}, globals = {}) {
  const source = readFileSync(asset("start/hmr-runtime.js"), "utf8").replaceAll("__OJ_DEV_BASE__", '"/app"');
  bus.send ??= () => true;
  const page = {
    console: { debug() {}, error() {}, warn() {} },
    __ojStartHmr: bus,
    setTimeout,
    clearTimeout,
    Date,
    ...globals,
  };
  page.globalThis = page;
  vm.createContext(page);
  vm.runInContext(`${LAZY_STUB}\n${source}`, page);
  return page.__rolldown_runtime__;
}

test("an import() request names the hot changes the page has, once the live-reload client says them", () => {
  const proxy = "/abs/src/note.ts?rolldown-lazy=1";
  // Before live-reload.js has run: nothing to name.
  assert.ok(!/[?&]h=/.test(lazyRuntime().lazyChunkUrl(proxy)));
  let has = null;
  const runtime = lazyRuntime({ hotHas: () => has });
  assert.ok(!/[?&]h=/.test(runtime.lazyChunkUrl(proxy)), "a page with no hot client names none");
  has = 0;
  assert.match(runtime.lazyChunkUrl(proxy), /&h=0$/);
  has = 3;
  assert.match(runtime.lazyChunkUrl(proxy), /&h=3$/);
});

// The live-reload client is the document's last tag, and the bundle can
// import before it: that request names neither stamp, and is answered as a
// page's that has all of the server's newest output. A page behind a change
// lacks a module of it, and asks again once it can say what it has.
test("an import() made before the page knows its stamps is asked again with them when its module cannot run", async () => {
  const proxy = "/abs/src/note.ts?rolldown-lazy=1";
  const page = (bus) => {
    const listeners = [];
    const runtime = lazyRuntime(bus, {
      document: { readyState: "loading" },
      addEventListener: (type, fn) => type === "load" && listeners.push(fn),
    });
    const asked = [];
    runtime.ojImport = async (url) => void asked.push(url);
    runtime.lazyTargets = new Map([[proxy, "src/note.ts"]]);
    return { runtime, asked, loaded: () => listeners.forEach((fn) => fn()) };
  };
  const settled = async (promise) => {
    let done = false;
    promise.then(() => (done = true));
    await new Promise((r) => setTimeout(r, 0));
    return done;
  };

  // Everything the module needs is there: nothing is waited for.
  const bus = {};
  const runs = page(bus);
  runs.runtime.isRunnableHere = () => true;
  assert.ok(await settled(runs.runtime.ojAskedUnnamed(proxy)));
  assert.deepEqual(runs.asked, []);

  // A module is missing: asked again as live-reload.js names the stamps.
  const behindBus = {};
  const behind = page(behindBus);
  behind.runtime.isRunnableHere = () => false;
  const again = behind.runtime.ojAskedUnnamed(proxy);
  assert.ok(!(await settled(again)), "it waits for the stamps");
  assert.deepEqual(behind.asked, []);
  behindBus.stamp = "1f-3";
  behindBus.hotHas = () => 2;
  behindBus.onStamps.splice(0).forEach((known) => known());
  await again;
  assert.equal(behind.asked.length, 1);
  assert.match(behind.asked[0], /&g=1f-3&h=2$/);

  // A document that finished loading with no live-reload client: the
  // import fails as it did, with nothing to wait for.
  const alone = page({});
  alone.runtime.isRunnableHere = () => false;
  const never = alone.runtime.ojAskedUnnamed(proxy);
  alone.loaded();
  await never;
  assert.deepEqual(alone.asked, []);

  // With the stamps known when it asks, the request named them: its answer
  // is the server's for this page, and nothing follows it.
  let followed = 0;
  const named = lazyRuntime({ stamp: "1f-3" });
  named.ojImport = async () => {};
  named.ojAskedUnnamed = async () => void followed++;
  await named.loadLazyChunk(proxy);
  assert.equal(followed, 0);
  // Without them, the check of what arrived follows the chunk.
  const unnamed = lazyRuntime();
  unnamed.ojImport = async () => {};
  unnamed.ojAskedUnnamed = async () => void followed++;
  await unnamed.loadLazyChunk(proxy);
  assert.equal(followed, 1);
});

// The whole path, as a page behind a change takes it: its `import()` asks
// before the stamps are known, the answer lacks the module the change made
// part of the entry, the live-reload client runs, the second answer brings
// the module, and the import resolves having thrown nothing.
test("an import() of a page behind a change, made before its stamps are known, resolves once it can name them", async () => {
  const proxy = "/abs/src/note.ts?rolldown-lazy=1";
  const bus = {};
  const runtime = lazyRuntime(bus, { document: { readyState: "loading" }, addEventListener() {} });
  runtime.isRunnableHere = (id) => id === "src/note.ts" && runtime.factories.has("src/dep.ts");
  const note = () => {
    // Its static import first, as a module's factory runs it.
    const dep = runtime.initModule("src/dep.ts");
    runtime.moduleCache.set("src/note.ts", { note: "note+" + dep.dep });
  };
  const asked = [];
  runtime.ojImport = async (url) => {
    asked.push(url);
    runtime.registerFactory("src/note.ts", note);
    // Only a request that names what the page has is answered with the
    // module the page lacks.
    if (/[?&]h=/.test(url)) {
      runtime.registerFactory("src/dep.ts", () => runtime.moduleCache.set("src/dep.ts", { dep: "dep" }));
    }
  };
  const imported = runtime.requestLazy("src/note.ts", proxy);
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(asked.length, 1, "it waits for the stamps");
  assert.ok(!/[?&][gh]=/.test(asked[0]), asked[0]);

  // live-reload.js runs.
  bus.stamp = "1f-3";
  bus.hotHas = () => 2;
  bus.onStamps.splice(0).forEach((known) => known());
  assert.deepEqual(await imported, { note: "note+dep" });
  assert.equal(asked.length, 2);
  assert.match(asked[1], /&g=1f-3&h=2$/);
});

test("an import() the server did not answer is asked for again, each request under a url of its own", async () => {
  const runtime = lazyRuntime();
  const proxy = "/abs/src/note.ts?rolldown-lazy=1";
  const first = runtime.lazyChunkUrl(proxy);
  assert.ok(first.startsWith("/app/@oj-start/hmr/lazy?id=%2Fabs%2Fsrc%2Fnote.ts%3Frolldown-lazy%3D1&clientId="), first);
  assert.notEqual(runtime.lazyChunkUrl(proxy), first, "the browser keeps a module, failed or not, by url");

  // The vm has no module loader: the import of the chunk fails, as the
  // browser's does when the server does not answer. Two call sites await it.
  const [a, b] = [runtime.requestLazy("src/note.ts", proxy), runtime.requestLazy("src/note.ts", proxy)];
  await assert.rejects(a);
  await assert.rejects(b);
  await new Promise((r) => setTimeout(r, 0));
  let asked = 0;
  runtime.loadLazyChunk = async () => {
    asked++;
    runtime.registerFactory("src/note.ts", (id) => runtime.moduleCache.set(id, { note: "fixed" }));
  };
  // The next import asks again; the first failure's handlers, both run by
  // now, do not drop the request that replaced it.
  const again = runtime.requestLazy("src/note.ts", proxy);
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(await again, { note: "fixed" });
  await runtime.requestLazy("src/note.ts", proxy);
  assert.equal(asked, 1);
});

test("an import() settles when a module with top-level await has finished, and rejects if it threw", async () => {
  const runtime = lazyRuntime();
  let finish;
  runtime.loadLazyChunk = async () => {
    runtime.registerFactory("src/tla.ts", async (id) => {
      const exports = {};
      runtime.moduleCache.set(id, exports);
      await new Promise((r) => (finish = r));
      exports.done = true;
    });
  };
  let settled = false;
  const imported = runtime
    .requestLazy("src/tla.ts", "/abs/src/tla.ts?rolldown-lazy=1")
    .then((m) => ((settled = true), m));
  await new Promise((r) => setTimeout(r, 5));
  assert.equal(settled, false, "the import settled before the module finished evaluating");
  finish();
  assert.deepEqual(await imported, { done: true });

  runtime.loadLazyChunk = async () => {
    runtime.registerFactory("src/throws.ts", async (id) => {
      runtime.moduleCache.set(id, {});
      await null;
      throw new Error("tla threw");
    });
  };
  const proxy = "/abs/src/throws.ts?rolldown-lazy=1";
  await assert.rejects(runtime.requestLazy("src/throws.ts", proxy), /tla threw/);
  await assert.rejects(runtime.requestLazy("src/throws.ts", proxy), /tla threw/, "as a module that threw stays failed");
});

test("a module compiled after a hot update waits for the page to have applied it", async () => {
  const runtime = lazyRuntime();
  let applied = false;
  const waited = runtime.ojPatched(2).then(() => (applied = runtime.hmr.applied));
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(applied, false, "it did not wait for update 2");
  // Woken by the updates as they are applied, not by a timer of its own.
  runtime.hmr.applied = 1;
  runtime.hmr.wake();
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(applied, false, "update 1 is not update 2");
  // Taken in is not applied.
  runtime.hmr.lastSeq = 2;
  runtime.hmr.wake();
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(applied, false, "update 2 is counted, not applied");
  runtime.hmr.applied = 2;
  runtime.hmr.wake();
  assert.equal(await waited, 2);
  // Nothing sent: nothing to wait for.
  await lazyRuntime().ojPatched(0);
});

test("a page that is about to reload, or that the update never reaches, does not hold the import", async () => {
  const reloading = lazyRuntime();
  const waited = reloading.ojPatched(5);
  reloading.hmr.requestReload("a sequence gap");
  await waited;

  // The bound, on a clock the test turns.
  const warned = [];
  const source = readFileSync(asset("start/hmr-runtime.js"), "utf8").replaceAll("__OJ_DEV_BASE__", '""');
  const timers = [];
  const page = {
    console: { debug() {}, error() {}, warn: (m) => warned.push(m) },
    __ojStartHmr: { send: () => true },
    setTimeout: (fn, ms, arg) => timers.push(() => fn(arg)),
    clearTimeout() {},
    Date,
  };
  page.globalThis = page;
  vm.createContext(page);
  vm.runInContext(`${LAZY_STUB}\n${source}`, page);
  const late = page.__rolldown_runtime__.ojPatched(3);
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(timers.length, 1);
  timers[0]();
  await late;
  assert.match(warned[0], /hot update 3 did not reach this page/);
});

// While the editor's gate holds a change, the server asks the page whether it
// already runs the held modules a compiled chunk carries.
const HELD_STUB = `class DevRuntime {
  constructor(id) {
    this.clientId = id; this.moduleCache = new Map(); this.factories = new Map(); this.factoryStamps = new Map();
    this.lazyRequests = new Map(); this.staticImports = new Map(); this.rowStamps = new Map();
  }
  registerFactory(id, fn, stamp = 0) {
    if (stamp < (this.factoryStamps.get(id) ?? 0)) return;
    this.factoryStamps.set(id, stamp);
    this.factories.set(id, fn);
  }
  registerGraph(delta) {
    for (let i = 0; i < delta.localCount; i++) {
      const id = delta.ids[i];
      if (delta.stamps) this.rowStamps.set(id, delta.stamps[i] ?? 0);
      this.staticImports.set(id, { edges: delta.edges[i].map((j) => delta.ids[j]) });
    }
  }
}`;

function heldRuntime() {
  const source = readFileSync(asset("start/hmr-runtime.js"), "utf8").replaceAll("__OJ_DEV_BASE__", '""');
  const page = { console: { debug() {}, error() {} }, __ojStartHmr: {}, queueMicrotask, setTimeout, Date };
  page.globalThis = page;
  vm.createContext(page);
  vm.runInContext(`${HELD_STUB}\n${source}`, page);
  return page.__rolldown_runtime__;
}

test("a chunk carrying held modules is taken only by a page that runs them all; one the server lost waits for the flush", async () => {
  const runtime = heldRuntime();
  const asked = [];
  runtime.ojImport = async (url) => {
    asked.push(url);
    if (url.includes("lazy_held_gone")) throw new TypeError("Failed to fetch dynamically imported module");
  };
  const proxy = "/abs/src/lazy.ts?rolldown-lazy=1";

  // The page never ran one of them: it asks again, to wait for the flush.
  runtime.moduleCache.set("src/util.ts", {});
  await runtime.ojLazyWhileHeld(["src/util.ts", "src/other.ts"], "/@oj-start/hmr/lazy_held_0.js", proxy);
  assert.equal(asked.length, 1);
  assert.match(asked[0], /^\/@oj-start\/hmr\/lazy\?id=.*&held=1$/);

  // It runs them all: it takes the chunk.
  asked.length = 0;
  runtime.moduleCache.set("src/other.ts", {});
  await runtime.ojLazyWhileHeld(["src/util.ts", "src/other.ts"], "/@oj-start/hmr/lazy_held_1.js", proxy);
  assert.deepEqual(asked, ["/@oj-start/hmr/lazy_held_1.js"]);

  // The kept chunk is gone: the module is asked for once more, to be
  // answered after the flush (not for another chunk to take, which could
  // be gone in turn, without end).
  asked.length = 0;
  await runtime.ojLazyWhileHeld(["src/util.ts"], "/@oj-start/hmr/lazy_held_gone.js", proxy);
  assert.equal(asked.length, 2);
  assert.match(asked[1], /^\/@oj-start\/hmr\/lazy\?id=.*&held=1$/);
});

test("a taken chunk leaves the held modules' factories, graph rows and stamps as the page has them", async () => {
  const runtime = heldRuntime();
  const patch = () => "the patch's factory";
  // The flush came while the chunk was on its way: its patch is applied.
  runtime.registerFactory("src/util.ts", patch, 7);
  runtime.registerGraph({ ids: ["src/util.ts", "src/dep-new.ts"], localCount: 1, edges: [[1]], stamps: { 0: 7 } });

  // The chunk, compiled before the flush, as the server brackets it.
  runtime.ojSkipHeld(["src/util.ts"]);
  runtime.registerGraph({
    ids: ["src/lazy.ts", "src/util.ts", "src/dep-old.ts"],
    localCount: 2,
    edges: [[1], [2]],
    stamps: { 0: 3, 1: 9 },
  });
  runtime.registerFactory("src/lazy.ts", () => "lazy");
  runtime.registerFactory("src/util.ts", () => "the held factory", 9);

  assert.equal(runtime.factories.get("src/util.ts")("src/util.ts"), patch());
  assert.equal(runtime.factoryStamps.get("src/util.ts"), 7);
  assert.deepEqual(runtime.staticImports.get("src/util.ts").edges, ["src/dep-new.ts"]);
  assert.equal(runtime.rowStamps.get("src/util.ts"), 7);
  // What the chunk carries besides is taken, its edge to the held module too.
  assert.ok(runtime.factories.has("src/lazy.ts"));
  assert.deepEqual(runtime.staticImports.get("src/lazy.ts").edges, ["src/util.ts"]);
  assert.equal(runtime.rowStamps.get("src/lazy.ts"), 3);

  // Only for that chunk's evaluation.
  await new Promise((r) => setTimeout(r, 0));
  runtime.registerFactory("src/util.ts", () => "a later patch", 10);
  assert.equal(runtime.factoryStamps.get("src/util.ts"), 10);
});

// rolldown's own DevRuntime (the file its hmr plugin inlines ahead of
// hmr-runtime.js), from the cargo registry at the version Cargo.lock pins:
// what `requestLazy` does with a factory already in the page is rolldown's.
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

function loadRealRuntime(file) {
  const common = readFileSync(file, "utf8").replaceAll("export class", "class");
  const source = readFileSync(asset("start/hmr-runtime.js"), "utf8")
    .replaceAll("__OJ_DEV_BASE__", '""')
    .replaceAll("import(/* @vite-ignore */", "__import(");
  const log = [];
  const urls = new Map();
  const page = {
    log,
    console: { debug() {}, warn() {}, error: (...m) => log.push("error " + m.join(" ")) },
    location: { reload: () => log.push("location.reload") },
    setTimeout,
    clearTimeout,
    queueMicrotask,
    __toESM: (x) => x,
    __toCommonJS: (x) => x,
    __exportAll: () => {},
    __reExport: () => {},
    __ojStartHmr: { send: (msg) => (log.push(msg), true), post: (msg) => log.push(msg) },
    __import: async (url) => {
      const key = [...urls.keys()].find((k) => url.startsWith(k));
      if (!key) throw new TypeError("Failed to fetch dynamically imported module: " + url);
      log.push("fetch " + key);
      return urls.get(key)();
    },
  };
  page.globalThis = page;
  vm.createContext(page);
  vm.runInContext(`${common}\n${source}`, page);
  return { runtime: page.__rolldown_runtime__, log, urls };
}

const realRuntime = rolldownRuntimeFile();

// A page on a route that reads `label`; `about` (behind an import(), never
// run here) reads it too. The patch for an edit of `label` carries `about`
// as it is then. `about` is then edited alone, and imported.
function editedAfterItsImport({ runtime, urls }, ran) {
  runtime.registerGraph({
    ids: ["index", "label", "about", "root"],
    localCount: 4,
    edges: [[1], [], [1], [0]],
    dynamicEdges: { 3: [2] },
  });
  runtime.registerModule("root");
  runtime.registerModule("index");
  runtime.registerModule("label", { exports: { v: 1 } });
  runtime.createModuleHotContext("index").accept();
  urls.set("/patch-1", () => {
    runtime.registerGraph({
      ids: ["about", "index", "label"],
      localCount: 3,
      edges: [[2], [2], []],
      stamps: { 0: 1, 1: 1, 2: 1 },
    });
    runtime.registerFactory(
      "about",
      (id) => (runtime.registerModule(id, { exports: { about: "v1" } }), ran.push("about v1")),
      1,
    );
    runtime.registerFactory(
      "index",
      (id) => (runtime.registerModule(id), runtime.createModuleHotContext(id).accept()),
      1,
    );
    runtime.registerFactory("label", (id) => runtime.registerModule(id, { exports: { v: 2 } }), 1);
  });
  const about2 = () => {
    runtime.registerGraph({ ids: ["about", "label"], localCount: 1, edges: [[1]], stamps: { 0: 2 } });
    runtime.registerFactory(
      "about",
      (id) => (runtime.registerModule(id, { exports: { about: "v2" } }), ran.push("about v2")),
      2,
    );
  };
  return about2;
}

test(
  "a module edited after a patch carried its old code is imported as edited (rolldown's runtime)",
  { skip: realRuntime || process.env.CI ? false : "rolldown_plugin_hmr is not in the cargo registry" },
  async () => {
    assert.ok(realRuntime, "rolldown_plugin_hmr's runtime file is in the cargo registry");
    const page = loadRealRuntime(realRuntime);
    const { runtime, urls, log } = page;
    const ran = [];
    const about2 = editedAfterItsImport(page, ran);
    urls.set("/patch-2", about2);
    runtime.ojApply({ url: "/patch-1", seq: 1, changedIds: ["label"] });
    await runtime.hmr.queue;
    runtime.ojApply({ url: "/patch-2", seq: 2, changedIds: ["about"] });
    await runtime.hmr.queue;
    assert.deepEqual(ran, [], "nothing ran the module the page has not imported");
    await runtime.requestLazy("about", "/abs/about?rolldown-lazy=1");
    assert.deepEqual(ran, ["about v2"]);
    assert.ok(
      !log.includes("location.reload") && !log.some((l) => l?.type === "oj:reload-needed"),
      JSON.stringify(log),
    );
  },
);

test(
  "a patch for a module the page has not run that cannot be fetched leaves the module to be asked for (rolldown's runtime)",
  { skip: realRuntime || process.env.CI ? false : "rolldown_plugin_hmr is not in the cargo registry" },
  async () => {
    assert.ok(realRuntime, "rolldown_plugin_hmr's runtime file is in the cargo registry");
    const page = loadRealRuntime(realRuntime);
    const { runtime, urls, log } = page;
    const ran = [];
    const about2 = editedAfterItsImport(page, ran);
    // The second patch is gone; the server answers the import with the module as it is.
    urls.set("/@oj-start/hmr/lazy", about2);
    runtime.ojApply({ url: "/patch-1", seq: 1, changedIds: ["label"] });
    await runtime.hmr.queue;
    runtime.ojApply({ url: "/patch-2", seq: 2, changedIds: ["about"] });
    await runtime.hmr.queue;
    await runtime.requestLazy("about", "/abs/about?rolldown-lazy=1");
    assert.deepEqual(ran, ["about v2"]);
    assert.ok(log.includes("fetch /@oj-start/hmr/lazy"), JSON.stringify(log));
    assert.ok(
      !log.includes("location.reload") && !log.some((l) => l?.type === "oj:reload-needed"),
      JSON.stringify(log),
    );
  },
);

test(
  "a listener of an update that awaits a first import() does not hold the update (rolldown's runtime)",
  { skip: realRuntime || process.env.CI ? false : "rolldown_plugin_hmr is not in the cargo registry" },
  async () => {
    assert.ok(realRuntime, "rolldown_plugin_hmr's runtime file is in the cargo registry");
    const { runtime, urls, log } = loadRealRuntime(realRuntime);
    runtime.registerGraph({ ids: ["app", "a"], localCount: 2, edges: [[1], []] });
    runtime.registerModule("app");
    runtime.registerModule("a");
    const app = runtime.createModuleHotContext("app");
    app.accept();
    const done = [];
    app.on("vite:beforeUpdate", async () => {
      await runtime.requestLazy("x", "/abs/x?rolldown-lazy=1");
      done.push("before");
    });
    runtime.createModuleHotContext("other").on("my:event", async () => {
      await runtime.requestLazy("y", "/abs/y?rolldown-lazy=1");
      done.push("custom");
    });
    // The server's answers name the last update it sent this page.
    let sent = 0;
    urls.set("/@oj-start/hmr/lazy?id=%2Fabs%2Fx", async () => {
      await runtime.ojPatched(sent);
      runtime.registerFactory("x", (id) => runtime.registerModule(id, { exports: {} }));
    });
    urls.set("/@oj-start/hmr/lazy?id=%2Fabs%2Fy", async () => {
      await runtime.ojPatched(sent);
      runtime.registerFactory("y", (id) => runtime.registerModule(id, { exports: {} }));
    });
    urls.set("/patch", () => {
      runtime.registerFactory("a", (id) => runtime.registerModule(id), sent);
      runtime.registerFactory(
        "app",
        (id) => (
          runtime.registerModule(id),
          runtime.initModule("a"),
          runtime.createModuleHotContext(id).accept(),
          log.push("app re-ran")
        ),
        sent,
      );
    });
    const within = (promise, what) =>
      Promise.race([promise, new Promise((_, no) => setTimeout(() => no(new Error(what + " never settled")), 2000))]);

    sent = 1;
    runtime.ojApply({ url: "/patch", seq: 1, changedIds: ["a"] });
    await within(runtime.hmr.queue, "the update whose listener imports");
    assert.deepEqual(done, ["before"]);
    assert.equal(log.filter((l) => l === "app re-ran").length, 1);

    // A custom event's listener, with update 2 sent and not yet taken in
    // (its frame is behind the event in the socket's queue).
    sent = 2;
    await within(runtime.hmr.notify("my:event", {}), "the custom event's listener");
    assert.deepEqual(done, ["before", "custom"]);
    runtime.ojApply({ url: "/patch", seq: 2, changedIds: ["a"] });
    await within(runtime.hmr.queue, "the next update");
    assert.equal(runtime.hmr.applied, 2);
    assert.equal(log.filter((l) => l === "app re-ran").length, 2, JSON.stringify(log));
  },
);

// Under Vite a module is a request the server answers as the file is now:
// a page cannot be left without one. Here it can (an update that left a
// module out), and nothing it holds can be trusted to run on.
const storageOf = (map = new Map()) => ({
  getItem: (k) => (map.has(k) ? map.get(k) : null),
  setItem: (k, v) => map.set(k, String(v)),
});

test("a module the page has no factory for reloads the page, and still throws to its caller", () => {
  const runtime = loadRuntime(undefined, { missing: ["src/gone.ts"], storage: storageOf() });
  assert.throws(() => runtime.initModule("src/gone.ts"), /No factory registered for module src\/gone\.ts/);
  assert.deepEqual(JSON.parse(JSON.stringify(runtime.log)), [
    { type: "oj:reload-needed", reason: "no factory for module src/gone.ts" },
  ]);
  // Asked once, however many modules find it missing.
  assert.throws(() => runtime.initModule("src/gone.ts"));
  assert.equal(runtime.log.length, 1);
  // Any other error is the module's own.
  const other = loadRuntime(undefined, { storage: storageOf() });
  other.initModule("src/a.tsx");
  assert.deepEqual(other.log, ["run src/a.tsx"]);
});

test("a module still missing right after the reload it asked for is not reloaded for again", () => {
  const storage = storageOf();
  const clock = { now: 1000 };
  const load = () => loadRuntime(undefined, { missing: ["src/gone.ts", "src/other.ts"], storage, clock });
  const asked = (runtime) => runtime.log.filter((l) => l.type === "oj:reload-needed").length;
  const first = load();
  assert.throws(() => first.initModule("src/gone.ts"));
  assert.equal(asked(first), 1);
  // The document the reload brought, missing it again: the output lacks it.
  clock.now += 2000;
  const second = load();
  assert.throws(() => second.initModule("src/gone.ts"), /No factory registered/);
  assert.equal(asked(second), 0, "a reload loop");
  assert.deepEqual(second.log, ["warn [oj] no factory for module src/gone.ts, and reloading did not bring it"]);
  // Another module is another matter, and so is the same one much later.
  assert.throws(() => second.initModule("src/other.ts"));
  assert.equal(asked(second), 1);
  clock.now += 60000;
  const third = load();
  assert.throws(() => third.initModule("src/gone.ts"));
  assert.equal(asked(third), 1);
});

// The server compiles a chunk against its account of what the page holds
// (what its bundle evaluates as it loads, and what it was sent since), and
// that account can name a module the page never got: a hot update it was
// behind, a module a change moved from a lazy chunk into the entry's graph,
// an account made anew after a change. The page is the one that knows what
// it holds (Vite answers each import a module runs from the file): it asks
// for the modules it lacks by name, once.
test("an import() whose chunk refers to a module the page lacks asks for that module by name", async () => {
  const proxy = "/abs/src/note.ts?rolldown-lazy=1";
  const runtime = lazyRuntime({ stamp: "1f-3", hotHas: () => 2 });
  runtime.lazyTargets = new Map([[proxy, "src/note.ts"]]);
  runtime.staticImports = new Map();
  const asked = [];
  runtime.ojImport = async (url) => {
    asked.push(url);
    if (asked.length === 1) {
      // The chunk: the module's factory, importing a module the server took
      // the page to hold (`src/lib/shared.ts`) and one the page has run.
      runtime.registerFactory("src/note.ts", () => {});
      runtime.staticImports.set("src/note.ts", { edges: ["src/lib/shared.ts", "src/lib/ran.ts"] });
    } else {
      runtime.registerFactory("src/lib/shared.ts", () => {});
    }
  };
  runtime.moduleCache.set("src/lib/ran.ts", {});
  assert.deepEqual([...runtime.ojLacking("src/note.ts")], ["src/note.ts"], "before the chunk, the module itself");

  await runtime.loadLazyChunk(proxy);
  assert.equal(asked.length, 2, asked.join("\n"));
  assert.match(asked[1], /&g=1f-3&h=2&lacks=src%2Flib%2Fshared\.ts$/);
  assert.deepEqual([...runtime.ojLacking("src/note.ts")], [], "the second answer brought it");

  // A chunk whose modules the page can all run is followed by nothing.
  const whole = lazyRuntime({ stamp: "1f-3", hotHas: () => 2 });
  whole.lazyTargets = new Map([[proxy, "src/note.ts"]]);
  whole.staticImports = new Map([["src/note.ts", { edges: ["src/lib/ran.ts"] }]]);
  whole.moduleCache.set("src/lib/ran.ts", {});
  const wholeAsked = [];
  whole.ojImport = async (url) => {
    wholeAsked.push(url);
    whole.registerFactory("src/note.ts", () => {});
  };
  await whole.loadLazyChunk(proxy);
  assert.equal(wholeAsked.length, 1);

  // Two modules lacking, each named once, each encoded on its own with the
  // list's commas between them; a module they import that the page lacks
  // too has a row only once they came, and is named in turn.
  const chain = lazyRuntime({ stamp: "1f-3", hotHas: () => 2 });
  chain.lazyTargets = new Map([[proxy, "src/note.ts"]]);
  chain.staticImports = new Map();
  const chainAsked = [];
  chain.ojImport = async (url) => {
    chainAsked.push(url);
    if (chainAsked.length === 1) {
      chain.registerFactory("src/note.ts", () => {});
      chain.staticImports.set("src/note.ts", { edges: ["src/a,b.ts", "src/b.ts", "src/a,b.ts"] });
    } else if (chainAsked.length === 2) {
      chain.registerFactory("src/a,b.ts", () => {});
      chain.staticImports.set("src/a,b.ts", { edges: ["src/c.ts"] });
      chain.registerFactory("src/b.ts", () => {});
    } else {
      chain.registerFactory("src/c.ts", () => {});
    }
  };
  await chain.loadLazyChunk(proxy);
  assert.equal(chainAsked.length, 3, chainAsked.join("\n"));
  assert.match(chainAsked[1], /&lacks=src%2Fa%2Cb\.ts,src%2Fb\.ts$/);
  assert.match(chainAsked[2], /&lacks=src%2Fc\.ts$/);

  // A module the answer does not bring is not asked for again: it is left
  // to the runtime's `initModule`, which reloads the page for it.
  const never = lazyRuntime({ stamp: "1f-3", hotHas: () => 2 });
  never.lazyTargets = new Map([[proxy, "src/note.ts"]]);
  never.staticImports = new Map([["src/note.ts", { edges: ["src/x.ts"] }]]);
  const neverAsked = [];
  never.ojImport = async (url) => {
    neverAsked.push(url);
    never.registerFactory("src/note.ts", () => {});
  };
  await never.loadLazyChunk(proxy);
  assert.equal(neverAsked.length, 1 + 1, neverAsked.join("\n"));
  assert.match(neverAsked[1], /&lacks=src%2Fx\.ts$/);

  // A chain longer than the page asks for: three asks, then `initModule`.
  const deep = lazyRuntime({ stamp: "1f-3", hotHas: () => 2 });
  deep.lazyTargets = new Map([[proxy, "src/note.ts"]]);
  deep.staticImports = new Map();
  const deepAsked = [];
  deep.ojImport = async (url) => {
    const n = deepAsked.push(url);
    const at = n === 1 ? "src/note.ts" : `src/d${n - 1}.ts`;
    deep.registerFactory(at, () => {});
    deep.staticImports.set(at, { edges: [`src/d${n}.ts`] });
  };
  await deep.loadLazyChunk(proxy);
  assert.equal(deepAsked.length, 1 + 3, deepAsked.join("\n"));

  // A request for the lacking modules that fails does not reject the
  // import: the chunk arrived, and `initModule` decides as before.
  const failing = lazyRuntime({ stamp: "1f-3", hotHas: () => 2 });
  failing.lazyTargets = new Map([[proxy, "src/note.ts"]]);
  failing.staticImports = new Map([["src/note.ts", { edges: ["src/x.ts"] }]]);
  let failingAsked = 0;
  failing.ojImport = async () => {
    if (++failingAsked > 1) throw new TypeError("Failed to fetch dynamically imported module");
    failing.registerFactory("src/note.ts", () => {});
  };
  await failing.loadLazyChunk(proxy);
  assert.equal(failingAsked, 2);
});

// A request names at most 64 of the modules the page lacks: the list is
// part of its URL. The rest are named by the next request, and none is
// dropped on the way.
test("a request for the modules a page lacks names at most 64; the next names the rest", async () => {
  const proxy = "/abs/src/note.ts?rolldown-lazy=1";
  const runtime = lazyRuntime({ stamp: "1f-3", hotHas: () => 2 });
  runtime.lazyTargets = new Map([[proxy, "src/note.ts"]]);
  runtime.staticImports = new Map();
  const many = Array.from({ length: 70 }, (_, i) => `src/m${i}.ts`);
  const named = (url) => url.split("&lacks=")[1].split(",").map(decodeURIComponent);
  const asked = [];
  runtime.ojImport = async (url) => {
    asked.push(url);
    if (asked.length === 1) {
      runtime.registerFactory("src/note.ts", () => {});
      runtime.staticImports.set("src/note.ts", { edges: many });
      return;
    }
    // The server sends what was named.
    for (const id of named(url)) runtime.registerFactory(id, () => {});
  };
  await runtime.loadLazyChunk(proxy);
  assert.equal(asked.length, 3, asked.join("\n"));
  assert.deepEqual(named(asked[1]), many.slice(0, 64));
  assert.deepEqual(named(asked[2]), many.slice(64));
  assert.deepEqual([...runtime.ojLacking("src/note.ts")], [], "every named module came");
});
