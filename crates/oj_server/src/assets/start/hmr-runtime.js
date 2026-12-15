// SPDX-License-Identifier: MIT

// The Start dev client's HMR runtime: rolldown's `devMode.implement`, so it is
// inlined into the client bundle right after rolldown's own `DevRuntime` (the
// store, the executor and the request helpers; it makes no HMR decisions).
// The decisions follow Vite's bundled dev client (shared/bundledDevHmr.ts):
// a push names the modules an edit changed, the ones whose factory it made
// stale, and the generation of the rebuild. The page marks its factories
// stale, walks its own graph from the changed modules up to the ones that
// accept the change, pulls the code it lacks from the dev server with a
// description of what it holds (`DevRuntime.ensureRunnable`), re-runs the
// update, and reloads when no boundary accepts it. A lazy `import()` is a
// pull too (`requestLazy`), with the module as a lazy root.
// Pushes come over the page's /@oj-start/hmr socket, owned by live-reload.js
// and reached through `globalThis.__ojStartHmr`: either script may load first.

var __ojBus = (globalThis.__ojStartHmr ??= {});

// How soon after a reload for a module with no factory the same module,
// missing again, is not reloaded for: the reload did not bring it.
var NO_FACTORY_AGAIN = 15000;

// The generation of the output this document loaded, as the dev server wrote
// it into the document (a page whose output is not the engine's has none).
var GENERATION_META = "oj-start-generation";

// rolldown's `MissingFactoryError`: a module the page was to run and has no
// code for.
function ojMissingFactory(err) {
  return (
    err instanceof Error && typeof err.id === "string" && err.message === `No factory registered for module ${err.id}`
  );
}

class OjHotContext {
  constructor(client, id) {
    this.client = client;
    this.id = id;
    if (!client.dataMap.has(id)) client.dataMap.set(id, {});
    // A re-executed module registers its callbacks and listeners again
    // (Vite's HMRContext drops the stale ones by owner).
    const mod = client.hotModules.get(id);
    if (mod) mod.callbacks = [];
    const stale = client.ownListeners.get(id);
    if (stale) {
      for (const [event, fns] of stale) {
        const list = client.listeners.get(event);
        if (list)
          client.listeners.set(
            event,
            list.filter((l) => !fns.includes(l)),
          );
      }
    }
    this.own = new Map();
    client.ownListeners.set(id, this.own);
  }
  get data() {
    return this.client.dataMap.get(this.id);
  }
  accept(deps, callback) {
    if (typeof deps === "function" || !deps) this.acceptDeps([this.id], ([mod]) => deps?.(mod));
    else if (typeof deps === "string") this.acceptDeps([deps], ([mod]) => callback?.(mod));
    else if (Array.isArray(deps)) this.acceptDeps(deps, callback);
    else throw new Error("invalid hot.accept() usage.");
  }
  // Vite's `acceptExports`: the module accepts an update that changes only
  // these exports (plugin-react's refresh wrapper).
  acceptExports(names, callback) {
    const exports = typeof names === "string" ? [names] : [...names];
    this.acceptDeps([this.id], ([mod]) => callback?.(mod), exports);
  }
  acceptDeps(deps, fn = () => {}, exports) {
    const mod = this.client.hotModules.get(this.id) || { id: this.id, callbacks: [] };
    mod.callbacks.push({ deps, fn, exports });
    this.client.hotModules.set(this.id, mod);
  }
  dispose(cb) {
    this.client.disposeMap.set(this.id, cb);
  }
  prune(cb) {
    this.client.pruneMap.set(this.id, cb);
  }
  decline() {}
  // Bundled dev never sends `vite:invalidate` to the server: no rebuild
  // happens, the page re-runs the importers itself, pulling the code it
  // lacks like any update.
  invalidate(message) {
    // Read now: the queued walk runs after the update whose accept callback
    // called this, and that update clears `currentFirstInvalidatedBy`.
    const firstInvalidatedBy = this.client.currentFirstInvalidatedBy ?? this.id;
    this.client.notify("vite:invalidate", { path: this.id, message, firstInvalidatedBy });
    this.client.invalidateLocally(this.id, firstInvalidatedBy, message);
  }
  on(event, cb) {
    const add = (map) => {
      const list = map.get(event) || [];
      list.push(cb);
      map.set(event, list);
    };
    add(this.client.listeners);
    add(this.own);
  }
  off(event, cb) {
    const drop = (map) => {
      const list = map.get(event);
      if (!list) return;
      const pruned = list.filter((l) => l !== cb);
      if (pruned.length) map.set(event, pruned);
      else map.delete(event);
    };
    drop(this.client.listeners);
    drop(this.own);
  }
  // To the dev server's `server.ws.on(event)` listeners; one sent before the
  // socket (or live-reload.js) is up waits for it, as Vite's transport does.
  send(event, data) {
    const msg = { type: "custom", event, data };
    if (__ojBus.post) __ojBus.post(msg);
    else (__ojBus.outbox ??= []).push(msg);
  }
}

// Vite's BundledDevHMRClient: the walk, the acceptance record, dispose and
// data, the apply queue and the reload decision. The runtime is a store.
class OjHmrClient {
  constructor(runtime) {
    this.runtime = runtime;
    this.hotModules = new Map();
    this.disposeMap = new Map();
    this.pruneMap = new Map();
    this.dataMap = new Map();
    this.listeners = new Map();
    // Each module's own listeners, by event (Vite's ctxToListenersMap).
    this.ownListeners = new Map();
    this.queue = Promise.resolve();
    // How many `notify` calls are waiting on their listeners (`ojCaughtUp`).
    this.listening = 0;
    this.lastSeq = 0;
    this.reloadPending = false;
    // The newest generation this page knew when the last build error came.
    this.errorGen = -1;
    // The newest generation a push announced, applied or still queued.
    this.receivedGen = -1;
    this.currentFirstInvalidatedBy = undefined;
  }

  // An `import()` a listener awaits must not wait for the update this call
  // is part of (`ojCaughtUp`): the update is waiting for the listener.
  async notify(event, data) {
    const cbs = this.listeners.get(event);
    if (!cbs) return;
    this.listening++;
    try {
      await Promise.allSettled(cbs.map((cb) => cb(data)));
    } finally {
      this.listening--;
    }
  }

  // Call when a build error is shown. An update pulls its code first, and
  // the pull can wait behind the next build. When that build fails, its
  // error arrives before the older update is applied, and that update must
  // not clear the error.
  recordError() {
    this.errorGen = Math.max(this.runtime.knownGen, this.receivedGen);
  }

  isSelfAccepted(id) {
    return this.acceptsDep(id, id);
  }

  acceptsDep(parent, id) {
    return this.hotModules.get(parent)?.callbacks.some((c) => !c.exports && c.deps.includes(id)) ?? false;
  }

  acceptedExports(id) {
    let accepted;
    for (const c of this.hotModules.get(id)?.callbacks ?? []) {
      if (!c.exports) continue;
      accepted ??= new Set();
      for (const name of c.exports) accepted.add(name);
    }
    return accepted;
  }

  acceptsAllExports(id, accepted) {
    const exports = this.runtime.loadExports(id);
    if (typeof exports !== "object" || exports == null) return false;
    return Object.keys(exports).every((name) => accepted.has(name));
  }

  importsOnlyAccepted(parent, id, accepted) {
    return this.runtime.getImportedBindings(parent, id)?.every((name) => accepted.has(name)) ?? false;
  }

  // Vite's computeHmrUpdate: the modules to re-run and the boundaries that
  // accept them, or the reason a full reload is needed. `caughtUpIds` are
  // walked after `changedIds` and without `firstInvalidatedBy`: a new edit
  // of the module that called `invalidate()` is a normal update.
  compute(changedIds, firstInvalidatedBy, caughtUpIds = []) {
    const boundaries = [];
    const updateSet = new Set();
    const seen = new Set();
    for (const [ids, by] of [
      [changedIds, firstInvalidatedBy],
      [caughtUpIds, undefined],
    ]) {
      for (const id of ids) {
        if (!this.runtime.isExecuted(id)) continue;
        const reload = this.bubble(id, [id], updateSet, boundaries, by, seen);
        if (reload) return { reload };
      }
    }
    return { boundaries, updateSet: [...updateSet] };
  }

  bubble(id, stack, updateSet, boundaries, firstInvalidatedBy, seen) {
    if (seen.has(id)) return;
    seen.add(id);
    updateSet.add(id);
    if (firstInvalidatedBy !== undefined && id === firstInvalidatedBy) {
      return `update propagated back to ${firstInvalidatedBy}, which called import.meta.hot.invalidate()`;
    }
    const acceptedExports = this.acceptedExports(id);
    const selfAccepted =
      this.isSelfAccepted(id) || (acceptedExports !== undefined && this.acceptsAllExports(id, acceptedExports));
    if (selfAccepted || acceptedExports) {
      boundaries.push({ boundary: id, acceptedVia: id, circular: this.circular(id, stack), by: firstInvalidatedBy });
      if (selfAccepted) return;
    }
    const parents = this.runtime.getImporters(id).filter((p) => this.runtime.isExecuted(p));
    // No importer that ran: an entry, which `apply` handles, or a module
    // that is no longer imported, where the update stops.
    if (!parents.length) return;
    for (const parent of parents) {
      const chain = [...stack, parent];
      if (this.acceptsDep(parent, id)) {
        boundaries.push({
          boundary: parent,
          acceptedVia: id,
          circular: this.circular(parent, chain),
          by: firstInvalidatedBy,
        });
        continue;
      }
      if (acceptedExports && this.importsOnlyAccepted(parent, id, acceptedExports)) continue;
      if (!stack.includes(parent)) {
        const reload = this.bubble(parent, chain, updateSet, boundaries, firstInvalidatedBy, seen);
        if (reload) return reload;
      }
    }
  }

  // An accepted module inside an import loop cannot recover its execution
  // order (Vite's isNodeWithinCircularImports).
  circular(node, nodeChain, currentChain = [node], seen = new Set()) {
    if (seen.has(node)) return false;
    seen.add(node);
    for (const importer of this.runtime.getImporters(node)) {
      if (importer === node) continue;
      if (nodeChain.includes(importer)) return true;
      if (!currentChain.includes(importer) && this.circular(importer, nodeChain, currentChain.concat(importer), seen)) {
        return true;
      }
    }
    return false;
  }

  // A push from the server (an `oj:hmr` frame): the changed and stale
  // modules, the generation, and this socket's sequence number.
  push(frame) {
    this.receivedGen = Math.max(this.receivedGen, frame.gen);
    this.queue = this.queue.then(() => this.applyPush(frame)).catch((err) => this.failed(err, frame.changedIds));
  }

  // The page opened a new socket (live-reload.js): the server numbers the
  // pushes of each socket from one. Queued, behind the pushes the old
  // socket brought.
  socketOpened() {
    this.queue = this.queue.then(() => {
      this.lastSeq = 0;
    });
  }

  // Pulls the missed updates and applies them, with the changes that a
  // catch-up outside an update brought (a lazy load, for example). A push
  // can come before the page ran its output, and the output then runs the
  // code from before the push, so this also runs once the output ran.
  catchUpMissedUpdates() {
    return (this.queue = this.queue
      .then(async () => {
        if (this.reloadPending || (!this.runtime.missedUpdate() && !this.runtime.hasCaughtUpChanges())) return;
        await this.runUpdate([]);
      })
      .catch((err) => this.failed(err, [])));
  }

  invalidateLocally(id, firstInvalidatedBy, message) {
    console.debug(`[oj] invalidate ${id}${message ? `: ${message}` : ""}`);
    this.queue = this.queue
      .then(() => this.applyInvalidate(id, firstInvalidatedBy))
      .catch((err) => this.failed(err, id));
  }

  // Vite's warnFailedUpdate: the page keeps running, the next edit retries.
  failed(err, path) {
    if (!(err instanceof Error) || !err.message.includes("fetch")) console.error("[oj]", err);
    console.error(
      `[oj] Failed to reload ${path}. This could be due to syntax errors or importing non-existent modules. (see errors above)`,
    );
  }

  // The page opened on a failed build, so its own bundle never ran: only a
  // reload recovers it. Otherwise the update clears the error overlay.
  beforeApply() {
    return __ojBus.beforeApply ? __ojBus.beforeApply() : "continue";
  }

  // Who invalidated is each boundary's own (`by`), as it is each entry's
  // of Vite's update payload: an edit walked with the answer to an
  // invalidation has none.
  payload(boundaries) {
    return {
      type: "update",
      updates: boundaries.map((b) => ({
        type: "js-update",
        path: b.boundary,
        acceptedPath: b.acceptedVia,
        timestamp: Date.now(),
        isWithinCircularImport: b.circular,
        firstInvalidatedBy: b.by,
      })),
    };
  }

  async applyPush({ changedIds, staleIds, gen, seq }) {
    if (this.reloadPending) return;
    if (seq !== this.lastSeq + 1) {
      return this.requestReload(`update sequence gap (expected ${this.lastSeq + 1}, got ${seq})`);
    }
    this.lastSeq = seq;
    const alreadyApplied = gen <= this.runtime.appliedGen;
    this.runtime.markStale(staleIds, gen);
    // A catch-up in an earlier answer already brought these changes.
    if (!alreadyApplied) await this.runUpdate(changedIds);
    // Not awaited: the next update does not wait for code that may never run.
    if (!this.reloadPending) void this.runtime.refetchDropped();
  }

  async applyInvalidate(id, firstInvalidatedBy) {
    if (this.reloadPending) return;
    // Not the module itself, as Vite's server leaves self-imports out of an
    // invalidation's importers (server/environment.ts `invalidateModule`): a
    // Fast Refresh module imports itself to compare its exports
    // (@vitejs/plugin-react's `import(import.meta.url)`), and walking up
    // from it would find the invalidation back where it started and reload.
    const importers = this.runtime.getImporters(id).filter((p) => p !== id && this.runtime.isExecuted(p));
    if (!importers.length) return this.requestReload(`no importers to handle the invalidation of ${id}`);
    await this.runUpdate(importers, firstInvalidatedBy);
  }

  // Lazy loads and `loadDynamic` are not queued behind updates. When one of
  // them changes the page during an `await`, `apply` finds the update
  // outdated, and it is prepared again.
  async runUpdate(changedIds, firstInvalidatedBy) {
    let caughtUpIds = [];
    for (let attempts = 1; ; attempts++) {
      const update = await this.prepareUpdate(changedIds, caughtUpIds, firstInvalidatedBy);
      if (!update) return;
      // None of the changed modules has run in this page.
      if (!update.updateSet.length) return this.markApplied(update);
      const notify = update.boundaries.length > 0;
      const payload = this.payload(update.boundaries);
      if (notify) await this.notify("vite:beforeUpdate", payload);
      if (update.gen > this.errorGen && this.beforeApply() === "reload") return;
      if (await this.apply(update, firstInvalidatedBy)) {
        if (notify) await this.notify("vite:afterUpdate", payload);
        return;
      }
      if (attempts === 3) return this.requestReload("the page kept changing during the hmr update");
      caughtUpIds = update.caughtUpIds;
    }
  }

  // Walks from `changedIds` and makes sure every module of the update can
  // run, pulling the missing code from the server. Nothing is removed from
  // the module cache yet. `undefined` when a full reload was requested.
  // An answer can report updates this page did not handle yet (a catch-up):
  // their changed modules join the walk, which runs once more. A module that
  // ran during the request may import a module of the update, so a changed
  // `registerCount` also makes the walk run again.
  async prepareUpdate(changedIds, caughtUpIds, firstInvalidatedBy) {
    for (let catchUps = 0; ;) {
      const registerCount = this.runtime.registerCount;
      const update = this.compute(changedIds, firstInvalidatedBy, caughtUpIds);
      if (update.reload) return this.requestReload(update.reload);
      // A reload found with the old import edges saves the request; `apply`
      // checks again with the new ones.
      const entry = this.entryWithoutBoundary(update);
      if (entry !== undefined) return this.requestReload(`no hmr boundary found for module ${entry}`);
      let result;
      try {
        result = await this.runtime.ensureRunnable(new Set(update.updateSet));
      } catch (err) {
        return this.requestReload(`failed to request the hmr patch: ${err}`);
      }
      if (result.type === "ready") {
        if (this.runtime.registerCount !== registerCount) continue;
        return { ...update, caughtUpIds, gen: this.runtime.knownGen, registerCount };
      }
      if (result.type === "reload") return this.requestReload(result.reason);
      // A pull that left before the push of this update can bring the push's
      // own changes again, which adds nothing to the walk and is not counted.
      const walked = new Set([...changedIds, ...caughtUpIds]);
      const added = result.changedIds.filter((id) => !walked.has(id));
      if (added.length > 0 && ++catchUps === 2) {
        return this.requestReload("the server kept reporting missed hmr updates");
      }
      caughtUpIds = [...caughtUpIds, ...added];
    }
  }

  // An entry of the update that nothing runs again: the page started each
  // entry, and only a page load starts it again, so such an entry needs a
  // reload. A boundary runs its accepted module again, and that module runs
  // the static imports the update removed from the module cache.
  entryWithoutBoundary(update) {
    const entries = update.updateSet.filter((id) => this.runtime.isEntry(id));
    if (entries.length === 0) return undefined;
    const updateSet = new Set(update.updateSet);
    const run = new Set();
    const queue = update.boundaries.map((b) => b.acceptedVia);
    while (queue.length) {
      const id = queue.pop();
      if (run.has(id) || !updateSet.has(id)) continue;
      run.add(id);
      // Only static imports count: an `import()` inside a function may not
      // run again, and skipping a top-level one only costs a reload.
      queue.push(...(this.runtime.staticImports.get(id)?.edges ?? []));
    }
    return entries.find((id) => !run.has(id));
  }

  // False, with nothing changed, when the update is outdated: a module ran
  // or a catch-up dropped a factory after the walk. This check and the
  // removal from the module cache stay in one synchronous step.
  async apply(update, firstInvalidatedBy) {
    if (this.runtime.registerCount !== update.registerCount || !this.runtime.canRun(new Set(update.updateSet))) {
      return false;
    }
    // The patch may have removed an import that ran an entry again.
    const entry = this.entryWithoutBoundary(update);
    if (entry !== undefined) {
      this.requestReload(`no hmr boundary found for module ${entry}`);
      return true;
    }
    // Collected before the caches drop: re-execution registers new ones.
    const applies = update.boundaries.map((b) => ({
      ...b,
      callbacks: this.hotModules.get(b.boundary)?.callbacks.filter((c) => c.deps.includes(b.acceptedVia)) ?? [],
    }));
    for (const id of update.updateSet) this.runtime.removeModuleCache(id);
    this.markApplied(update);
    for (const { boundary, acceptedVia, circular, callbacks, by } of applies) {
      let fresh;
      try {
        this.runtime.initModule(acceptedVia);
        fresh = this.runtime.loadExports(acceptedVia);
      } catch (err) {
        if (circular) {
          this.requestReload(`${acceptedVia} is within a circular import`);
          return true;
        }
        throw err;
      }
      try {
        this.currentFirstInvalidatedBy = by ?? firstInvalidatedBy;
        for (const { deps, fn } of callbacks) fn(deps.map((dep) => (dep === acceptedVia ? fresh : undefined)));
      } finally {
        this.currentFirstInvalidatedBy = undefined;
      }
      console.debug(`[oj] hot updated: ${boundary === acceptedVia ? boundary : `${acceptedVia} via ${boundary}`}`);
    }
    return true;
  }

  markApplied(update) {
    this.runtime.appliedGen = Math.max(this.runtime.appliedGen, update.gen);
  }

  disposeModule(id) {
    const dispose = this.disposeMap.get(id);
    if (dispose) dispose(this.dataMap.get(id));
  }

  // The page was to run a module it has no factory for: what it holds is
  // not what the server's output is made of. Under Vite there is no such
  // state, every module being a request the server answers as the file is
  // now; here nothing the page holds can be trusted to run on, so the page
  // reloads onto the server's current output. Once: the same module missing
  // again right after that reload is missing from the output itself, and
  // reloading would only loop.
  missingFactory(id) {
    if (this.reloadPending) return;
    let key;
    let last = null;
    try {
      key = "oj:start:no-factory:" + location.pathname;
      last = JSON.parse(sessionStorage.getItem(key));
    } catch {}
    if (last && last.id === id && Date.now() - last.at < NO_FACTORY_AGAIN) {
      console.warn(`[oj] no factory for module ${id}, and reloading did not bring it`);
      return;
    }
    try {
      sessionStorage.setItem(key, JSON.stringify({ id, at: Date.now() }));
    } catch {}
    this.requestReload(`no factory for module ${id}`);
  }

  // The server reloads the page once its bundle output covers every change
  // (a reload straight away could load the bundle from before this edit).
  requestReload(reason) {
    if (this.reloadPending) return;
    this.reloadPending = true;
    console.debug(`[oj] full reload needed: ${reason}`);
    if (!__ojBus.send || !__ojBus.send({ type: "oj:reload-needed", reason })) location.reload();
  }
}

class OjDevRuntime extends DevRuntime {
  constructor(clientId) {
    super(clientId);
    // Unknown until the document says which output it loaded (below): a
    // request then leaves `g` out, and the server fills in the generation of
    // the output it serves.
    this.knownGen = -1;
    const hmr = (this.hmr = new OjHmrClient(this));
    this.hooks = {
      createModuleHotContext: (id) => new OjHotContext(hmr, id),
      onModuleCacheRemoval: (id) => hmr.disposeModule(id),
      onMissingFactory: (id) => hmr.missingFactory(id),
      onReloadNeeded: (reason) => hmr.requestReload(reason),
      onCaughtUp: () => hmr.catchUpMissedUpdates(),
    };
    const generation =
      typeof document !== "undefined"
        ? document.querySelector(`meta[name="${GENERATION_META}"]`)?.getAttribute("content")
        : null;
    if (generation) this.setOutputGeneration(Number(generation));
  }
  // The pull: an update's missing code, a lazy `import()`, a `loadDynamic`.
  // `oj_s` names the run of the dev server that rendered the document (its
  // stamp, as the socket names it), so a page of another run is told to
  // reload rather than answered as one of this run's; `oj_c` is this
  // page's id, as its socket announces it.
  patchUrl(query) {
    const stamp = __ojBus.stamp;
    const run = stamp == null ? "" : `&oj_s=${encodeURIComponent(stamp)}`;
    return `${__OJ_DEV_BASE__}/@oj-start/hmr/patch.js?${query}${run}&oj_c=${encodeURIComponent(this.clientId)}`;
  }
  haveUrl() {
    return `${__OJ_DEV_BASE__}/@oj-start/hmr/have`;
  }
  // The lazy roots by id as well as by number: a dev server that runs no
  // engine yet (a boot that restored the bundle from the cache) knows no
  // numbers, and answers from the bundle on disk by id.
  encodeHave(updateIds, lazyIds, nonce) {
    let query = super.encodeHave(updateIds, lazyIds, nonce);
    if (lazyIds && lazyIds.size) query += `&oj_l=${[...lazyIds].map(encodeURIComponent).join(",")}`;
    return query;
  }
  // A module with top-level `await` is an async factory, which rolldown's
  // runtime starts and does not wait for: its promise is kept, so an
  // `import()` of the module settles when it has finished evaluating, and
  // rejects if it threw, as the module's own `import()` does in a browser.
  registerFactory(id, factory, gen, payload) {
    const runtime = this;
    return super.registerFactory(
      id,
      function (moduleId) {
        const result = factory(moduleId);
        if (result && typeof result.then === "function") {
          const evaluating = (runtime.evaluating ??= new Map());
          evaluating.set(moduleId, result);
          result.then(
            () => evaluating.get(moduleId) === result && evaluating.delete(moduleId),
            () => {},
          );
        }
        return result;
      },
      gen,
      payload,
    );
  }
  removeModuleCache(id) {
    this.evaluating?.delete(id);
    super.removeModuleCache(id);
  }
  // rolldown's `requestLazy`, with one step more: the catch-up a pull brought
  // is applied before the module runs. A lazy module is compiled against the
  // engine's graph as it is, and a module this page runs that the catch-up
  // changed must run its new code first (the route reads an export the edit
  // added, say): rolldown runs the module and applies the catch-up after it,
  // so that an update does not race a running module; here nothing of the
  // module has run yet. A catch-up that ends in a reload leaves the import
  // pending, for the page about to be replaced.
  requestLazy(id, isNodeMode) {
    let pending = this.lazyRequests.get(id);
    if (!pending) {
      const loaded = Promise.resolve().then(async () => {
        for (let loads = 0; loads < 2 && this.needsRequest(id); loads++) {
          this.throwIfReloadNeeded();
          if (!this.nums.has(id)) break;
          await this.pullPatch(new Set(), new Set([id]));
        }
        this.throwIfMissing([id]);
        await this.ojCaughtUp();
      });
      const started = loaded.then(() => {
        try {
          return this.initModule(id);
        } finally {
          this.notifyCaughtUp();
        }
      });
      pending = started;
      loaded.catch(() => {
        if (this.lazyRequests.get(id) === started) this.lazyRequests.delete(id);
        this.notifyCaughtUp();
      });
      this.lazyRequests.set(id, pending);
    }
    return pending
      .then((exports) => (this.moduleCache.get(id)?.isCommonJs ? this.__toESM(exports, isNodeMode) : exports))
      .then(async (exports) => {
        // The module, and the modules it imports statically, as far as they
        // are still evaluating (not everything that is: a module that awaits
        // this very import is).
        const seen = new Set([id]);
        for (const current of seen) {
          await this.evaluating?.get(current);
          for (const dep of this.staticImports.get(current)?.edges ?? []) seen.add(dep);
        }
        return exports;
      })
      .catch((err) => {
        // The page reloads for it (`missingFactory`): the import waits for
        // that, where its rejection would put the app's error screen up
        // over a page about to be replaced.
        if (ojMissingFactory(err) && this.hmr.reloadPending) return new Promise(() => {});
        throw err;
      });
  }
  // rolldown's `pullAndInit` (a plain `import()` in a factory), with the
  // catch-up applied before the module runs, as in `requestLazy`.
  async pullAndInit(id) {
    const roots = new Set([id]);
    try {
      for (let pulls = 0; pulls < 2 && this.needsRequest(id); pulls++) {
        this.throwIfReloadNeeded();
        await this.pullPatch(roots);
      }
      this.throwIfMissing(roots);
      await this.ojCaughtUp();
      return this.initModule(id);
    } finally {
      this.notifyCaughtUp();
    }
  }
  // The catch-up a pull brought, applied before the module runs. Not when
  // the importer is a listener of an update under way: the catch-up would
  // queue behind that update, which is waiting for the listener. The module
  // then runs as it is, as under Vite, and the catch-up follows the update
  // (`notifyCaughtUp`).
  async ojCaughtUp() {
    if (this.hasCaughtUpChanges() && !this.hmr.listening) await this.hmr.catchUpMissedUpdates();
    if (this.hmr.reloadPending) await new Promise(() => {});
  }
  ojApply(frame) {
    this.hmr.push(frame);
  }
}

// The id starts with the tag of the engine that made this bundle, which the
// dev server tells its pages apart by. The tag is set by the entry's first
// import, a module of its own: written here, it would change this chunk's
// name, and with it the name of every chunk that imports this one, each time
// an engine starts.
globalThis.__rolldown_runtime__ ??= new OjDevRuntime(
  `${globalThis.__ojEngine ?? ""}.${Date.now().toString(36)}${Math.random().toString(36).slice(2, 10)}`,
);
__ojBus.runtime = globalThis.__rolldown_runtime__;
__ojBus.onRuntime?.(globalThis.__rolldown_runtime__);
// The bundle's module scripts run before `DOMContentLoaded`, and a push can
// land while a large entry chunk still loads: the output then runs the code
// from before the push, and the page asks for the catch-up once it ran.
if (typeof document !== "undefined" && document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", () => __ojBus.runtime.hmr.catchUpMissedUpdates(), { once: true });
} else {
  __ojBus.runtime.hmr.catchUpMissedUpdates();
}
