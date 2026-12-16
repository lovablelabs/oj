// SPDX-License-Identifier: MIT

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { asset } from "./harness.mjs";

// live-reload.js in a page with a stub socket, document and HMR runtime;
// `log` records reloads, sends and the runtime's notified events.
// `ping` is the keepalive interval filled in (0: no watchdog); `clock.now`
// is what the page's Date.now reads, and `tick()` runs its intervals.
function loadPage({
  overlays = [],
  // The document's elements by selector (`querySelector`), each `{ nonce }`
  // or `{ attrs: { nonce } }`: the tags a policy's nonce is read from.
  elements = {},
  stamp = "null",
  hot = "null",
  ping = 0,
  hostname = "localhost",
  storage = new Map(),
  // What the bundle's runtime left on the shared bus before this script ran.
  bus = {},
  // What `fetch` answers (a Response-like), or throws: the dev server's
  // answer to the page's own request.
  fetch = async () => ({ ok: true }),
  // The urls of the document's stylesheet links, in document order.
  sheets = [],
  // What the page's Math.random returns.
  random = Math.random,
} = {}) {
  const log = [];
  // The document's stylesheet links, in order: each its rel, href, load and
  // error listeners, and whether it is in the document. `requested` lists
  // the href of every link put into it, the requests the browser makes.
  const links = [];
  const requested = [];
  const link = (href) => {
    const el = { rel: "stylesheet", href, disabled: false, isConnected: false, on: {} };
    el.addEventListener = (type, fn) => (el.on[type] ??= []).push(fn);
    el.cloneNode = () => Object.assign(link(el.href), { disabled: el.disabled });
    el.after = (next) => {
      links.splice(links.indexOf(el) + 1, 0, next);
      next.isConnected = true;
      requested.push(next.href);
    };
    el.remove = () => {
      const i = links.indexOf(el);
      if (i >= 0) links.splice(i, 1);
      el.isConnected = false;
    };
    return el;
  };
  for (const href of sheets) {
    const el = link(href);
    el.isConnected = true;
    links.push(el);
  }
  // Each link in the document that is waiting on its sheet gets `type`; a
  // disabled one is never fetched, so never settles.
  const settleSheets = (type) => {
    for (const el of links.filter((el) => !el.disabled)) {
      const fns = el.on[type] ?? [];
      el.on = {};
      fns.forEach((fn) => fn());
    }
  };
  const sockets = [];
  const timers = [];
  const intervals = [];
  const docListeners = {};
  const listeners = {};
  const clock = { now: 0 };
  const said = [];
  // What the client warned of in the console.
  const warned = [];
  // The elements the client appended to the document's head.
  const added = [];
  // The page's resource timeline: the entries of what it has fetched (the
  // url, and the response's status where the page was told one), and its
  // observers.
  const resources = [];
  const observers = [];
  class PerformanceObserver {
    constructor(seen) {
      observers.push(seen);
    }
    observe() {}
  }
  class WebSocket {
    constructor(url) {
      this.url = url;
      this.readyState = 0;
      sockets.push(this);
    }
    send(text) {
      log.push(["send", JSON.parse(text)]);
    }
    close(code, reason) {
      this.readyState = 3;
      this.closedWith = [code, reason];
      log.push(["close", sockets.indexOf(this)]);
    }
  }
  const page = {
    WebSocket,
    PerformanceObserver,
    performance: { getEntriesByType: (type) => (type === "resource" ? resources.slice() : []) },
    fetch: (...args) => fetch(...args),
    URL,
    console: { error() {}, debug() {}, warn: (line) => warned.push(line), log: (line) => said.push(line) },
    location: {
      protocol: "http:",
      host: hostname,
      hostname,
      origin: `http://${hostname}`,
      pathname: "/",
      href: `http://${hostname}/`,
      reload: () => log.push(["reload"]),
    },
    sessionStorage: {
      setItem: (k, v) => storage.set(k, String(v)),
      getItem: (k) => (storage.has(k) ? storage.get(k) : null),
      removeItem: (k) => storage.delete(k),
    },
    document: {
      readyState: "loading",
      activeElement: null,
      visibilityState: "visible",
      querySelectorAll: (sel) =>
        sel === "vite-error-overlay" ? overlays : sel === 'link[rel="stylesheet"]' ? links.slice() : [],
      querySelector: (sel) => {
        const el = elements[sel];
        return el ? { nonce: el.nonce ?? "", getAttribute: (name) => el.attrs?.[name] ?? null } : null;
      },
      // An element is its properties and attributes; the head keeps what
      // was appended to it.
      createElement: (tag) => {
        const el = { tag, attrs: {} };
        el.setAttribute = (name, value) => (el.attrs[name] = value);
        return el;
      },
      head: { appendChild: (el) => added.push(el) },
      addEventListener: (type, fn) => (docListeners[type] ??= []).push(fn),
    },
    addEventListener: (type, fn) => (listeners[type] ??= []).push(fn),
    Date: { now: () => clock.now },
    Math: Object.assign(Object.create(Math), { random }),
    // A timer is a function that runs it, and knows its delay (`ms`): a
    // handle of its own, as one function can be scheduled twice;
    // clearTimeout takes it back out.
    setTimeout: (fn, ms) => {
      const timer = () => fn();
      timer.ms = ms;
      timers.push(timer);
      return timer;
    },
    clearTimeout: (fn) => {
      const i = timers.indexOf(fn);
      if (i >= 0) timers.splice(i, 1);
    },
    setInterval: (fn, ms) => intervals.push({ fn, ms }),
    __ojStartHmr: Object.assign(bus, {
      runtime: {
        clientId: "c1",
        hmr: { notify: async (event, data) => log.push(["notify", event, data && { ...data }]) },
        ojApply: (msg) => log.push(["apply", msg.change]),
      },
    }),
  };
  page.window = { addEventListener() {}, scrollX: 0, scrollY: 0 };
  page.parent = { name: "the editor's window" };
  page.globalThis = page;
  vm.createContext(page);
  // Served as oj serves it: the shared socket watchdog ahead of the client.
  const source = (
    readFileSync(asset("socket-watchdog.js"), "utf8") + readFileSync(asset("start/live-reload.js"), "utf8")
  )
    .replaceAll("__HMR_ENABLE_OVERLAY__", "true")
    .replaceAll("__OJ_DEV_BASE__", '""')
    .replaceAll("__OJ_PAGE_STAMP__", stamp)
    .replaceAll("__OJ_HOT_CHANGE__", hot)
    .replaceAll("__OJ_PING_MS__", String(ping));
  vm.runInContext(source, page);
  const ws = () => sockets[sockets.length - 1];
  const open = () => {
    ws().readyState = 1;
    ws().onopen();
  };
  const receive = async (frame) => {
    ws().onmessage({ data: typeof frame === "string" ? frame : JSON.stringify(frame) });
    await new Promise((r) => setImmediate(r));
  };
  // The socket drops; the client's retry timer fires: a new socket.
  const reconnect = () => {
    ws().onclose();
    timers.splice(0).forEach((fn) => fn());
    return ws().url;
  };
  const tick = () => intervals.forEach(({ fn }) => fn());
  // Time passing on a running page: its watchdog ticks at its interval.
  const advanceTo = (t) => {
    const step = intervals.length ? intervals[0].ms : t - clock.now;
    while (clock.now + step < t) {
      clock.now += step;
      tick();
    }
    clock.now = t;
    tick();
  };
  const emit = (on, type, event = {}) => (on[type] || []).forEach((fn) => fn(event));
  return {
    bus: page.__ojStartHmr,
    added,
    links,
    requested,
    settleSheets,
    log,
    open,
    receive,
    reconnect,
    url: sockets[0].url,
    sockets,
    ws,
    timers,
    intervals,
    clock,
    tick,
    advanceTo,
    page,
    visible: () => emit(docListeners, "visibilitychange"),
    // The tab is hidden, or shown again.
    hide: () => {
      page.document.visibilityState = "hidden";
      emit(docListeners, "visibilitychange");
    },
    show: () => {
      page.document.visibilityState = "visible";
      emit(docListeners, "visibilitychange");
    },
    resume: () => emit(docListeners, "resume"),
    pagehide: (persisted) => emit(listeners, "pagehide", { persisted }),
    pageshow: (persisted) => emit(listeners, "pageshow", { persisted }),
    said,
    warned,
    online: () => emit(listeners, "online"),
    focus: () => emit(listeners, "focus"),
    pointerdown: () => emit(listeners, "pointerdown"),
    keydown: () => emit(listeners, "keydown"),
    // A window message, from the parent window unless `source` says otherwise.
    message: (data, source = page.parent) => emit(listeners, "message", { data, source }),
    // A promise rejection nothing in the page handled (a failed import()),
    // and the page's request to the server it leads to, settled.
    rejected: async (reason) => {
      emit(listeners, "unhandledrejection", { reason, preventDefault() {} });
      await new Promise((r) => setImmediate(r));
    },
    // The page fetched `url`: on its timeline, and told to its observers
    // unless `observed` is false (an entry the observer has yet to deliver).
    // `status`: the response's, as a browser that reports one has it
    // (PerformanceResourceTiming.responseStatus).
    fetched: (url, observed = true, status = undefined) => {
      const entry = status === undefined ? { name: url } : { name: url, responseStatus: status };
      resources.push(entry);
      if (observed) observers.forEach((seen) => seen({ getEntries: () => [entry] }));
    },
    // The page's timers come due.
    elapse: () => timers.splice(0).forEach((fn) => fn()),
  };
}

// The bundle can import() before this script, the document's last tag, has
// run: its runtime then waits on the bus to be told the stamps are there
// (hmr-runtime.js `ojStampsKnown`).
test("a runtime waiting for the page's stamps is told as soon as they are on the bus", () => {
  const seen = [];
  const bus = { onStamps: [() => seen.push([bus.stamp, bus.hotHas()]), () => seen.push("second")] };
  loadPage({ stamp: '"1f-3"', hot: "2", bus });
  // Told while the script ran, each once, with both stamps readable.
  assert.deepEqual(seen, [["1f-3", 2], "second"]);
  assert.deepEqual(bus.onStamps, []);
});

test("a plugin's custom frame reaches the page's hot.on listeners without a reload", async () => {
  const { log, open, receive } = loadPage();
  open();
  log.length = 0;
  await receive({ type: "custom", event: "app:pong", data: { n: 2 } });
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [["notify", "app:pong", { n: 2 }]]);
});

test("a reload frame notifies vite:beforeFullReload, then reloads", async () => {
  const { log, open, receive } = loadPage();
  open();
  log.length = 0;
  await receive("reload");
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    ["notify", "vite:beforeFullReload", { type: "full-reload" }],
    ["reload"],
  ]);
});

test("hot.send before the socket opens waits for it", () => {
  const { bus, log, open } = loadPage();
  bus.post({ type: "custom", event: "app:ping", data: 1 });
  assert.deepEqual(log, []);
  open();
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    ["send", { type: "oj:client", id: "c1" }],
    ["send", { type: "custom", event: "app:ping", data: 1 }],
  ]);
});

test("an overlay up before the first update reloads, as Vite's clearOverlayOrReloadOnFirstUpdate", () => {
  const closed = [];
  const { bus, log } = loadPage({ overlays: [{ close: () => closed.push(1) }] });
  assert.equal(bus.beforeApply(), "reload");
  assert.deepEqual(log, [["reload"]]);
  assert.deepEqual(closed, []);
});

test("after the first update, an update closes the overlay instead", () => {
  const overlays = [];
  const { bus, log } = loadPage({ overlays });
  assert.equal(bus.beforeApply(), "continue");
  const closed = [];
  overlays.push({ close: () => closed.push(1) });
  assert.equal(bus.beforeApply(), "continue");
  assert.deepEqual(closed, [1]);
  assert.deepEqual(log, []);
});

test("the socket names the document's stamp, so a change it missed while loading reloads it", () => {
  assert.equal(loadPage({ stamp: '"1f-4"' }).url, "ws://localhost/@oj-start/hmr?g=1f-4");
  assert.equal(loadPage().url, "ws://localhost/@oj-start/hmr");
});

test("a page found behind on connect reloads once per stamp, so a cached document cannot loop", async () => {
  const storage = new Map();
  const reloadsFor = async (stamp, frame) => {
    const { log, open, receive } = loadPage({ stamp, storage });
    open();
    log.length = 0;
    await receive(frame);
    return log.filter(([kind]) => kind === "reload").length;
  };
  assert.equal(await reloadsFor('"1f-4"', { type: "oj:behind" }), 1);
  // The reload served the same document again (a cache): no second reload.
  assert.equal(await reloadsFor('"1f-4"', { type: "oj:behind" }), 0);
  // A newer document that is behind again reloads.
  assert.equal(await reloadsFor('"1f-5"', { type: "oj:behind" }), 1);
  // A change that goes out while the page is open always reloads it.
  assert.equal(await reloadsFor('"1f-5"', "reload"), 1);
});

const reloadsIn = (log) => log.filter(([kind]) => kind === "reload").length;
const GONE = { type: "oj:chunk-gone", name: "about-DEADBEEF.js" };
const GONE_URL = "http://localhost/@oj-start/about-DEADBEEF.js";

test("a chunk gone from the server reloads the page that asked for it, and no other", async () => {
  // The page that asked: a lazy import of the route's chunk, answered 404.
  // Its router caught the rejection, so nothing but the server's frame says so.
  const asking = loadPage({ stamp: '"1f-4"' });
  asking.open();
  asking.fetched(GONE_URL);
  await asking.receive(GONE);
  assert.equal(reloadsIn(asking.log), 1);

  // A page that never asked for it is left alone: behind or not, nothing of
  // its own is broken, and an unknown frame must not reload it either.
  const other = loadPage({ stamp: '"1f-4"' });
  other.open();
  other.fetched("http://localhost/@oj-start/index-CAFEBABE.js");
  await other.receive(GONE);
  other.elapse();
  other.elapse();
  other.elapse();
  other.elapse();
  assert.equal(reloadsIn(other.log), 0);
  assert.equal(other.timers.length, 0, "it stops looking");

  // Another chunk's name, a frame without one, and a document the dev
  // server did not stamp: nothing.
  await asking.receive({ type: "oj:chunk-gone" });
  const unstamped = loadPage();
  unstamped.open();
  unstamped.fetched(GONE_URL);
  await unstamped.receive(GONE);
  assert.equal(reloadsIn(unstamped.log), 0);
});

// One tab's documents, one after another: each asks for `names` and is told
// each is gone. Returns how many times it reloaded.
const goneIn =
  (storage) =>
  async (stamp, ...names) => {
    const page = loadPage({ stamp, storage });
    page.open();
    for (const name of names) page.fetched(`http://localhost/@oj-start/${name}`);
    for (const name of names) await page.receive({ type: "oj:chunk-gone", name });
    return reloadsIn(page.log);
  };

test("a gone chunk reloads once per document and chunk, so a cached document cannot loop", async () => {
  const reloads = goneIn(new Map());
  assert.equal(await reloads('"1f-4"', "about-DEADBEEF.js"), 1);
  // The reload served the same document (a cache): it would fail the same way.
  assert.equal(await reloads('"1f-4"', "about-DEADBEEF.js"), 0);
  assert.equal(await reloads('"1f-5"', "about-DEADBEEF.js"), 1);
});

test("a tab that reloaded for one gone chunk reloads for the next, under the same stamp", async () => {
  // Hot updates rebundle and rename chunks without a reload, so the stamp
  // (the reloads the pages were sent) stays where it was: the document the
  // first reload brought is stamped as the one before it, and falls behind
  // the bundles the server keeps in its turn.
  const reloads = goneIn(new Map());
  assert.equal(await reloads('"1f-4"', "about-DEADBEEF.js"), 1);
  assert.equal(await reloads('"1f-4"', "about-CAFEBABE.js"), 1, "another chunk, later");
  assert.equal(await reloads('"1f-4"', "about-CAFEBABE.js"), 0, "the same one again is a cached document");
});

test("a later document reloads for a chunk an earlier one reloaded for: an edit taken back and made again", async () => {
  // Hot updates rename a chunk back and forth without a new stamp: a tab
  // reloads for a name, the edit is taken back (the name is the current
  // chunk's again) and made again, and a later document of the tab, which
  // names more hot changes, falls behind far enough to meet the same name
  // gone. The mark is the document's, so it reloads; the same document
  // served again from a cache does not.
  const storage = new Map();
  const reloads = async (hot) => {
    const page = loadPage({ stamp: '"1f-4"', hot, storage });
    page.open();
    page.fetched(GONE_URL);
    await page.receive(GONE);
    return [reloadsIn(page.log), page.warned];
  };
  const reloading = "[oj] a chunk of this page is gone from the dev server (about-DEADBEEF.js); reloading";
  const same =
    "[oj] a chunk of this page is gone from the dev server (about-DEADBEEF.js), and reloading served the same document";
  assert.deepEqual(await reloads("0"), [1, [reloading]]);
  assert.deepEqual(await reloads("0"), [0, [same]], "the same document again");
  assert.deepEqual(await reloads("4"), [1, [reloading]], "a later document, the same name");
  assert.deepEqual(await reloads("4"), [0, [same]], "and that one again");
});

test("a page that has the chunk loaded is not reloaded when another page finds it gone", async () => {
  // Two tabs: this one loaded the route's chunk (200) and runs it. The
  // server drops the name later, an older tab asks for it and gets a 404,
  // and the frame about that goes to every page. Only a request that was
  // not answered with the chunk is this page's own trouble.
  const healthy = loadPage({ stamp: '"1f-4"' });
  healthy.open();
  healthy.fetched(GONE_URL, true, 200);
  await healthy.receive(GONE);
  for (let i = 0; i < 4; i++) healthy.elapse();
  assert.equal(reloadsIn(healthy.log), 0, "it has the chunk");
  assert.deepEqual(healthy.warned, []);

  // Revalidated from the browser's cache counts as loaded too.
  const revalidated = loadPage({ stamp: '"1f-4"' });
  revalidated.open();
  revalidated.fetched(GONE_URL, true, 304);
  await revalidated.receive(GONE);
  for (let i = 0; i < 4; i++) revalidated.elapse();
  assert.equal(reloadsIn(revalidated.log), 0);

  // The page whose request failed reloads, read off the timeline or told
  // by its observer; so does one whose browser reports no status, or 0.
  for (const [observed, status] of [
    [true, 404],
    [false, 404],
    [true, undefined],
    [true, 0],
  ]) {
    const asking = loadPage({ stamp: '"1f-4"' });
    asking.open();
    asking.fetched(GONE_URL, observed, status);
    await asking.receive(GONE);
    assert.equal(reloadsIn(asking.log), 1, `observed ${observed}, status ${status}`);
  }

  // A page that loaded the chunk once and asks for it again later, when
  // it is gone (a stylesheet or a worker's script is fetched each time).
  const retried = loadPage({ stamp: '"1f-4"' });
  retried.open();
  retried.fetched(GONE_URL, true, 200);
  retried.fetched(GONE_URL, true, 404);
  await retried.receive(GONE);
  assert.equal(reloadsIn(retried.log), 1);
});

test("the document that is reloading for a gone chunk says so once", async () => {
  // The frame and the import's own rejection both speak of one failed
  // import. The frame reloads; the rejection, settled while the document
  // is still on its way out, finds the mark the frame left, and must not
  // say the reload served the same document: no reload has happened yet.
  const page = loadPage({ stamp: '"1f-4"' });
  page.open();
  page.fetched(GONE_URL);
  await page.receive(GONE);
  await page.rejected(new TypeError(`Failed to fetch dynamically imported module: ${GONE_URL}`));
  assert.equal(reloadsIn(page.log), 1);
  assert.deepEqual(page.warned, [
    "[oj] a chunk of this page is gone from the dev server (about-DEADBEEF.js); reloading",
  ]);
});

test("a document whose reload did not happen asks again for the next gone chunk", async () => {
  // The reload can be refused (a `beforeunload` prompt the user declines):
  // the document stays. The chunk it reloaded for is not asked about
  // again, by the frame or by the import's rejection; another chunk it
  // finds gone later is a reload of its own.
  const page = loadPage({ stamp: '"1f-4"' });
  page.open();
  page.fetched(GONE_URL);
  await page.receive(GONE);
  assert.equal(reloadsIn(page.log), 1);
  await page.receive(GONE);
  assert.equal(reloadsIn(page.log), 1, "the same chunk again");
  const next = "http://localhost/@oj-start/posts-CAFEBABE.js";
  page.fetched(next);
  await page.receive({ type: "oj:chunk-gone", name: "posts-CAFEBABE.js" });
  assert.equal(reloadsIn(page.log), 2, "another chunk, in the document that stayed");
  assert.deepEqual(page.warned, [
    "[oj] a chunk of this page is gone from the dev server (about-DEADBEEF.js); reloading",
    "[oj] a chunk of this page is gone from the dev server (posts-CAFEBABE.js); reloading",
  ]);
});

test("a cached document that asks for two gone chunks as it loads stops after one reload for each", async () => {
  const reloads = goneIn(new Map());
  const names = ["about-DEADBEEF.js", "posts-CAFEBABE.js"];
  // A real page is gone at its first reload; whichever frame the next
  // document hears first, each chunk is reloaded for once and no more.
  const first = await reloads('"1f-4"', names[0]);
  const second = await reloads('"1f-4"', ...names);
  assert.deepEqual([first, second], [1, 1], "one reload per chunk");
  for (let load = 0; load < 4; load++) assert.equal(await reloads('"1f-4"', ...names), 0, "then it stays");
});

test("the gone-chunk marks survive storage that holds something else, and stay bounded", async () => {
  const storage = new Map([["oj:start:stale-import:/", '"1f-4"']]);
  const reloads = goneIn(storage);
  // What an earlier client stored (a bare stamp) is not a list of marks.
  assert.equal(await reloads('"1f-4"', "about-DEADBEEF.js"), 1);
  for (let n = 0; n < 100; n++) await reloads('"1f-4"', `c${n}-AAAAAAAA.js`);
  assert.ok(JSON.parse(storage.get("oj:start:stale-import:/")).length <= 64);
});

test("the gone-chunk frame can outrun the 404 it is about", async () => {
  const page = loadPage({ stamp: '"1f-4"' });
  page.open();
  await page.receive(GONE);
  assert.equal(reloadsIn(page.log), 0, "not asked for yet");
  // The response lands; the timeline has it before the observer is told.
  page.fetched("http://localhost/@oj-start/about-DEADBEEF.js?v=1", false);
  page.elapse();
  assert.equal(reloadsIn(page.log), 1);
});

test("the chunk's name is matched under the dev base and percent-decoded", async () => {
  const page = loadPage({ stamp: '"1f-4"' });
  page.open();
  page.fetched("http://localhost/@oj-start/a%20b-DEADBEEF.js");
  await page.receive({ type: "oj:chunk-gone", name: "a b-DEADBEEF.js" });
  assert.equal(reloadsIn(page.log), 1);
});

test("with no frame, an uncaught failed import reloads only for the dev server's chunks, and only if it answers", async () => {
  const gone = new TypeError(`Failed to fetch dynamically imported module: ${GONE_URL}`);
  const reloads = async (reason, options = {}) => {
    const page = loadPage({ stamp: '"1f-4"', ...options });
    await page.rejected(reason);
    return reloadsIn(page.log);
  };
  const asked = [];
  assert.equal(
    await reloads(gone, {
      fetch: async (url, init) => {
        asked.push([url, init.method]);
        return { ok: true };
      },
    }),
    1,
  );
  assert.deepEqual(asked, [["/@oj-start/client-entry.js", "HEAD"]], "it asks the server first");
  // Firefox's and Safari's wording (Safari names no url).
  assert.equal(await reloads(new TypeError(`error loading dynamically imported module: ${GONE_URL}`)), 1);
  const safari = new TypeError("Importing a module script failed.");
  assert.equal(await reloads(safari), 1, "no socket open: nothing else would say so");
  // With the socket open the server names a gone chunk itself, and a message
  // with no url could be any import of the app's (a CDN script): left alone.
  const connected = loadPage({ stamp: '"1f-4"' });
  connected.open();
  await connected.rejected(safari);
  assert.equal(reloadsIn(connected.log), 0);
  // A message that names the dev server's chunk counts either way.
  await connected.rejected(gone);
  assert.equal(reloadsIn(connected.log), 1);
  // The server is not answering (restarting): the import failed for that,
  // and reloading would replace the page with a connection error.
  assert.equal(
    await reloads(gone, {
      fetch: async () => {
        throw new TypeError("Failed to fetch");
      },
    }),
    0,
  );
  assert.equal(await reloads(gone, { fetch: async () => ({ ok: false }) }), 0);
  // An import from somewhere else is the app's business.
  assert.equal(
    await reloads(new TypeError("Failed to fetch dynamically imported module: https://cdn.example/widget.js")),
    0,
  );
  // Any other rejection too, and a document the dev server did not stamp.
  assert.equal(await reloads(new Error("Failed to fetch")), 0);
  assert.equal(await reloads("not an error"), 0);
  assert.equal(await reloads(gone, { stamp: "null" }), 0);
});

test("a failed import the page and the server both report is reloaded for once", async () => {
  // An import nothing caught: the rejection names the chunk's url, and the
  // server's frame its name. A cached document that fails the same way hears
  // both again, in either order, and stays.
  const storage = new Map();
  const gone = new TypeError(`Failed to fetch dynamically imported module: ${GONE_URL}`);
  const first = loadPage({ stamp: '"1f-4"', storage });
  first.open();
  first.fetched(GONE_URL);
  await first.receive(GONE);
  assert.equal(reloadsIn(first.log), 1, "the frame reloads it");
  const again = loadPage({ stamp: '"1f-4"', storage });
  again.open();
  again.fetched(GONE_URL);
  await again.rejected(gone);
  await again.receive(GONE);
  assert.equal(reloadsIn(again.log), 0, "the rejection is the same chunk gone");
});

test("the socket names the hot changes the document has, beside its stamp", () => {
  assert.equal(loadPage({ stamp: '"1f-4"', hot: "3" }).url, "ws://localhost/@oj-start/hmr?g=1f-4&h=3");
  assert.equal(loadPage({ hot: "0" }).url, "ws://localhost/@oj-start/hmr?h=0");
  // Without hot updates the document names none, and neither does the socket.
  assert.equal(loadPage({ stamp: '"1f-4"' }).url, "ws://localhost/@oj-start/hmr?g=1f-4");
});

test("frames the page applies raise the hot changes its next socket names", async () => {
  const { log, open, receive, reconnect } = loadPage({ stamp: '"1f-4"', hot: "3" });
  open();
  await receive({ type: "oj:hmr", url: "/@oj-start/hmr/hmr_patch_0.js", seq: 1, change: 4 });
  assert.deepEqual(
    log.filter(([k]) => k === "apply"),
    [["apply", 4]],
  );
  assert.equal(reconnect(), "ws://localhost/@oj-start/hmr?g=1f-4&h=4");
  open();
  // A style refresh is a change too; an older frame never lowers the count.
  await receive({ type: "oj:css", relink: false, add: [], change: 6 });
  await receive({ type: "oj:hmr", url: "/@oj-start/hmr/hmr_patch_1.js", seq: 2, change: 5 });
  assert.equal(reconnect(), "ws://localhost/@oj-start/hmr?g=1f-4&h=6");
  assert.equal(log.filter(([k]) => k === "reload").length, 0, "applying frames never reloads");
});

test("a change's end frame: named, the page has it; left out, it reloads unless its document is newer", async () => {
  const reloads = async (hot, frame) => {
    const { log, open, receive, reconnect } = loadPage({ stamp: '"1f-4"', hot });
    open();
    log.length = 0;
    await receive(frame);
    return { reloads: log.filter(([k]) => k === "reload").length, next: reconnect() };
  };
  // Named among the clients the change covered: it has the change.
  assert.deepEqual(await reloads("3", { type: "oj:change", change: 4, clients: ["c1", "c2"] }), {
    reloads: 0,
    next: "ws://localhost/@oj-start/hmr?g=1f-4&h=4",
  });
  // Left out (its client registered while the change was built): reload.
  assert.equal((await reloads("3", { type: "oj:change", change: 4, clients: ["c2"] })).reloads, 1);
  // Left out, but the document was rendered after the change: nothing missing.
  assert.equal((await reloads("4", { type: "oj:change", change: 4, clients: ["c2"] })).reloads, 0);
  assert.equal((await reloads("5", { type: "oj:change", change: 4, clients: ["c2"] })).reloads, 0);
});

test("a style refresh that lands first cannot hide a change the page was left out of", async () => {
  const { log, open, receive } = loadPage({ stamp: '"1f-4"', hot: "3" });
  open();
  log.length = 0;
  // The refresh raises the page's count past change 4 before 4's end frame.
  await receive({ type: "oj:css", relink: false, add: [], change: 5 });
  await receive({ type: "oj:change", change: 4, clients: ["c2"] });
  assert.equal(log.filter(([k]) => k === "reload").length, 1);
});

test("a page behind a hot change reloads once per document, so a cached document cannot loop", async () => {
  const storage = new Map();
  const reloadsFor = async (hot) => {
    const { log, open, receive } = loadPage({ stamp: '"1f-4"', hot, storage });
    open();
    log.length = 0;
    await receive({ type: "oj:behind", hot: true });
    return log.filter(([kind]) => kind === "reload").length;
  };
  assert.equal(await reloadsFor("3"), 1);
  // The reload served the same document again: no second reload.
  assert.equal(await reloadsFor("3"), 0);
  // A document that names newer changes, and is behind again, reloads.
  assert.equal(await reloadsFor("4"), 1);
});

// The keepalive: the server sends a frame at least every `ping` ms, and a
// socket silent for two intervals and a grace of one more (at most 10s) is
// presumed dead: 3000ms at a 1000ms ping. A connection dropped on the way
// without a close never fires onclose. The watchdog ticks every 500ms here.

test("the server's ping neither reloads the page, nor reaches its listeners, nor is answered", async () => {
  const { log, open, receive } = loadPage({ ping: 1000 });
  open();
  log.length = 0;
  // The server's own deadline runs on the protocol's ping, which the
  // browser answers without the page's scripts.
  await receive({ type: "oj:ping" });
  assert.deepEqual(log, []);
});

test("a ping counts at once, even behind a listener still busy with an update", async () => {
  const { open, receive, page, sockets, advanceTo } = loadPage({ ping: 1000 });
  open();
  // A plugin listener that never finishes holds the frame queue.
  page.__ojStartHmr.runtime.hmr.notify = () => new Promise(() => {});
  await receive({ type: "custom", event: "app:slow" });
  for (let t = 1000; t <= 6000; t += 1000) {
    advanceTo(t);
    await receive({ type: "oj:ping" });
  }
  assert.equal(sockets.length, 1, "heard before the queue, so the socket stays");
});

test("a socket silent past the deadline is replaced at once, naming the page's stamps", () => {
  const { log, open, sockets, clock, advanceTo, tick, timers } = loadPage({
    ping: 1000,
    stamp: '"1f-3"',
    hot: "4",
  });
  open();
  advanceTo(3000);
  assert.equal(sockets.length, 1, "not yet: 3000ms is the deadline itself");
  clock.now = 3001;
  tick();
  assert.equal(sockets.length, 2, "the silent socket was replaced");
  assert.ok(
    log.some((e) => e[0] === "close" && e[1] === 0),
    "the old socket was closed",
  );
  assert.equal(sockets[1].url, "ws://localhost/@oj-start/hmr?g=1f-3&h=4");
  assert.equal(timers.length, 0, "replaced now, not after the retry delay");
  assert.ok(!log.some((e) => e[0] === "reload"), "replacing the socket does not reload the page");
});

test("any frame keeps the socket: a busy socket outlives the deadline", async () => {
  const { open, receive, sockets, advanceTo } = loadPage({ ping: 1000 });
  open();
  for (let t = 1000; t <= 10000; t += 1000) {
    advanceTo(t);
    await receive(t % 2000 ? { type: "oj:ping" } : { type: "custom", event: "app:x" });
  }
  assert.equal(sockets.length, 1);
});

test("the replaced socket's late close starts no second reconnect", () => {
  const { open, sockets, advanceTo, timers } = loadPage({ ping: 1000 });
  open();
  const dead = sockets[0];
  advanceTo(3500);
  assert.equal(dead.onclose, null, "its handlers were detached first");
  assert.equal(dead.onmessage, null);
  assert.equal(timers.length, 0);
  assert.equal(sockets.length, 2);
});

test("a socket stuck connecting past the deadline is replaced too, after the retry's wait", () => {
  const { sockets, advanceTo, timers } = loadPage({ ping: 1000, random: () => 1 });
  advanceTo(3500);
  assert.equal(sockets[0].closedWith[1], "oj: no word from the dev server in 3000ms");
  assert.equal(sockets.length, 1, "it never opened: a failed try, so the next one waits");
  assert.equal(timers[0].ms, 1000);
  timers.splice(0).forEach((fn) => fn());
  assert.equal(sockets.length, 2);
});

test("a replaced socket says why, in the console and in its close", () => {
  const { open, sockets, advanceTo, said } = loadPage({ ping: 1000 });
  open();
  advanceTo(3500);
  assert.deepEqual(sockets[0].closedWith, [1000, "oj: no word from the dev server in 3000ms"]);
  assert.deepEqual(said, ["[oj] no word from the dev server in 3000ms; reconnecting"]);
});

test("a page that was itself stopped gives its socket one more ping before replacing it", async () => {
  const { open, receive, sockets, clock, tick } = loadPage({ ping: 1000 });
  open();
  // A breakpoint, an alert() or a frozen tab: nothing ran for 50s, and the
  // frames the server sent meanwhile wait to be delivered.
  clock.now = 50000;
  tick();
  assert.equal(sockets.length, 1, "not replaced on the first look after the stop");
  // They arrive: the socket was fine all along.
  await receive({ type: "oj:hmr", change: 1 });
  clock.now = 50500;
  tick();
  clock.now = 52500;
  tick();
  assert.equal(sockets.length, 1, "kept");
});

test("after a stop, a socket still silent once its grace ran out is replaced", () => {
  const { open, sockets, clock, tick, advanceTo } = loadPage({ ping: 1000 });
  open();
  clock.now = 50000;
  tick();
  assert.equal(sockets.length, 1);
  advanceTo(51900);
  assert.equal(sockets.length, 1, "one ping and a second of grace");
  advanceTo(52100);
  assert.equal(sockets.length, 2, "dead after all");
});

test("the grace comes once: a throttled tab, every tick late, still replaces a dead socket", () => {
  const { open, sockets, clock, tick } = loadPage({ ping: 1000 });
  open();
  // A hidden tab's timers run once a minute.
  clock.now = 60000;
  tick();
  assert.equal(sockets.length, 1, "the first late look grants the grace");
  clock.now = 120000;
  tick();
  assert.equal(sockets.length, 2, "the next one, still silent, does not grant it again");
});

test("the network coming back replaces a remote dev server's socket at once, silent or not", () => {
  const { open, sockets, advanceTo, online, said } = loadPage({ ping: 1000, hostname: "preview.example.dev" });
  open();
  advanceTo(500);
  online();
  assert.equal(sockets.length, 2, "a socket from before the network went is dead");
  assert.deepEqual(said, ["[oj] the network came back; reconnecting"]);
});

test("a dev server on this machine keeps its loopback socket when the network comes back", () => {
  const { open, sockets, advanceTo, online } = loadPage({ ping: 1000 });
  open();
  advanceTo(500);
  online();
  assert.equal(sockets.length, 1, "loopback survives a network change");
  advanceTo(2900);
  online();
  assert.equal(sockets.length, 1, "within the deadline still");
  advanceTo(3100);
  assert.equal(sockets.length, 2, "but a silent one is still replaced");
});

test("a tab coming back, or a frozen page resuming, checks at once instead of at the next tick", () => {
  const { open, sockets, clock, advanceTo, visible, resume } = loadPage({ ping: 1000 });
  open();
  advanceTo(1000);
  visible();
  assert.equal(sockets.length, 1, "a socket heard from in time stays");
  // A hidden, running tab: its watchdog kept ticking, the socket went silent.
  advanceTo(3400);
  clock.now = 3600;
  visible();
  assert.equal(sockets.length, 2, "becoming visible replaces it at once");
  open();
  // A frozen page: nothing ran for a minute, so its socket gets its grace,
  // and the resume after it, still silent, replaces it.
  clock.now = 63600;
  resume();
  assert.equal(sockets.length, 2, "the first look after the freeze grants the grace");
  clock.now = 65700;
  resume();
  assert.equal(sockets.length, 3, "a resumed page whose socket stays silent replaces it");
});

test("a replacement that hears from the server is kept", async () => {
  const { open, receive, sockets, advanceTo } = loadPage({ ping: 1000 });
  open();
  advanceTo(3500);
  assert.equal(sockets.length, 2);
  open();
  for (let t = 4000; t <= 8000; t += 1000) {
    advanceTo(t);
    await receive({ type: "oj:ping" });
  }
  assert.equal(sockets.length, 2);
});

test("a message is never written into a socket past its deadline: it waits for the new one", () => {
  const { bus, log, open, sockets, advanceTo, clock } = loadPage({ ping: 1000 });
  open();
  log.length = 0;
  advanceTo(3000);
  // Past the deadline before the watchdog's next tick.
  clock.now = 3200;
  bus.post({ type: "custom", event: "app:late", data: 1 });
  assert.equal(sockets.length, 2, "checked before the write, and replaced");
  assert.ok(!log.some((e) => e[0] === "send"), "nothing went into the dead socket");
  open();
  assert.deepEqual(JSON.parse(JSON.stringify(log.filter((e) => e[0] === "send"))), [
    ["send", { type: "oj:client", id: "c1" }],
    ["send", { type: "custom", event: "app:late", data: 1 }],
  ]);
});

test("a page going into the back/forward cache closes its socket; restored, it connects again", () => {
  const { open, sockets, pagehide, pageshow, timers, clock, tick } = loadPage({ ping: 1000, stamp: '"1f-3"' });
  open();
  pagehide(false);
  assert.equal(sockets[0].closedWith, undefined, "an unload that is not cached leaves the socket");
  pagehide(true);
  assert.deepEqual(sockets[0].closedWith, [1000, "oj: page cached"]);
  assert.equal(sockets[0].onclose, null, "its close starts no reconnect");
  assert.equal(timers.length, 0);
  clock.now = 60000;
  tick();
  clock.now = 120000;
  tick();
  assert.equal(sockets.length, 1, "the watchdog leaves a cached page alone");
  pageshow(true);
  assert.equal(sockets.length, 2, "restored, it connects again");
  assert.equal(sockets[1].url, "ws://localhost/@oj-start/hmr?g=1f-3");
  pageshow(true);
  assert.equal(sockets.length, 2, "once");
});

test("a retry scheduled before the back/forward cache does not open a second socket after it", () => {
  const { open, sockets, pagehide, pageshow, timers } = loadPage({ ping: 1000 });
  open();
  // The socket closes just before the page is cached: a retry is pending,
  // and timers stop while the page is in the cache.
  sockets[0].onclose();
  assert.equal(timers.length, 1);
  pagehide(true);
  pageshow(true);
  assert.equal(sockets.length, 2, "restored, it connects");
  assert.equal(timers.length, 0, "and the stale retry is gone");
  timers.splice(0).forEach((fn) => fn());
  assert.equal(sockets.length, 2, "one socket, not two");
});

test("with no keepalive interval there is no watchdog", () => {
  const { open, sockets, clock, tick, intervals, visible } = loadPage({ ping: 0 });
  open();
  assert.equal(intervals.length, 0);
  clock.now = 10 * 60 * 1000;
  tick();
  visible();
  assert.equal(sockets.length, 1);
});

// Reconnecting (socket-watchdog.js, ojSocketRetry): 1s after a close, then
// twice as long after each failed try, to 30s at most; a random part takes
// up to half of each wait off. After 17 tries the client gives up. A hidden
// tab does not try; a sign that someone is back runs the waiting try at once.

// The waits between the tries while the socket keeps closing unopened.
const waits = ({ ws, timers }, tries) => {
  const seen = [];
  for (let i = 0; i < tries; i++) {
    ws().onclose();
    seen.push(timers[0].ms);
    timers.splice(0).forEach((fn) => fn());
  }
  return seen;
};

test("a closed socket is retried after 1s, then each failed try waits twice as long, to 30s at most", () => {
  const whole = waits(loadPage({ random: () => 1 }), 8);
  assert.deepEqual(whole, [1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]);
  const halved = waits(loadPage({ random: () => 0 }), 8);
  assert.deepEqual(halved, [500, 1000, 2000, 4000, 8000, 15000, 15000, 15000], "the random part takes up to half");
});

const GAVE_UP = "[oj] the dev server did not answer; click or focus this page to try again";

test("after 17 tries, about 5 minutes, the client gives up and says so once", () => {
  const whole = loadPage({ random: () => 1 });
  const halved = loadPage({ random: () => 0 });
  assert.equal(
    waits(whole, 17).reduce((a, b) => a + b),
    391000,
  );
  assert.equal(
    waits(halved, 17).reduce((a, b) => a + b),
    195500,
  );
  assert.equal(whole.sockets.length, 18);
  whole.ws().onclose();
  assert.equal(whole.timers.length, 0, "no 18th try is scheduled");
  assert.deepEqual(whole.warned, [GAVE_UP]);
});

// A page that gave up: 17 failed tries, the 18th socket closed.
const gaveUp = (options) => {
  const page = loadPage({ random: () => 1, ...options });
  waits(page, 17);
  page.ws().onclose();
  return page;
};

for (const [sign, give] of [
  ["the tab is shown", (page) => (page.hide(), page.show())],
  ["a frozen page resumes", (page) => page.resume()],
]) {
  test(`a client that gave up tries at once when ${sign}, and from then on on the whole schedule`, () => {
    const page = gaveUp();
    give(page);
    assert.equal(page.sockets.length, 19, "one try at once");
    assert.deepEqual(waits(page, 3), [1000, 2000, 4000], "the count started over, as Phoenix's socket does");
  });
}

for (const [sign, give] of [
  ["the tab is focused", (page) => page.focus()],
  ["the page is clicked", (page) => page.pointerdown()],
  ["a key is pressed in the page", (page) => page.keydown()],
  ["the page is restored from the back/forward cache", (page) => page.pageshow(true)],
  ["the network comes back", (page) => page.online()],
  ["the editor around it asks", (page) => page.message({ type: "oj:reconnect" })],
]) {
  test(`a client that gave up tries once when ${sign}`, () => {
    const page = gaveUp();
    give(page);
    assert.equal(page.sockets.length, 19, "one try at once");
    give(page);
    assert.equal(page.sockets.length, 19, "a second sign while it connects adds none");
    page.ws().onclose();
    assert.equal(page.timers.length, 0, "it failed: given up again, no waits");
    assert.deepEqual(page.warned, [GAVE_UP], "said once");
  });
}

test("a client that gave up and connects again on a sign starts the count over", () => {
  const page = gaveUp();
  page.focus();
  page.open();
  assert.deepEqual(waits(page, 3), [1000, 2000, 4000]);
});

test("only the parent window's oj:reconnect of that shape starts a try", () => {
  const page = gaveUp();
  page.message({ type: "oj:reconnect" }, {});
  page.message("oj:reconnect");
  page.message({ type: "oj:connect" });
  page.message(null);
  assert.equal(page.sockets.length, 18);
  page.message({ type: "oj:reconnect", from: "editor" });
  assert.equal(page.sockets.length, 19);
});

test("a connected client ignores the signs", () => {
  const page = loadPage();
  page.open();
  page.hide();
  page.show();
  page.focus();
  page.pointerdown();
  page.keydown();
  page.pageshow(false);
  page.resume();
  page.message({ type: "oj:reconnect" });
  page.online();
  assert.equal(page.sockets.length, 1);
});

test("a client that gave up in a hidden tab spends nothing on focus or the network", () => {
  const page = gaveUp();
  page.hide();
  page.focus();
  page.online();
  page.message({ type: "oj:reconnect" });
  assert.equal(page.sockets.length, 18);
  page.show();
  assert.equal(page.sockets.length, 19, "shown: one try");
});

test("a client that gave up and is restored from the back/forward cache opens one socket", () => {
  const page = gaveUp();
  page.pagehide(true);
  page.pageshow(true);
  assert.equal(page.sockets.length, 19);
});

test("a sign runs a waiting try at once, and the waits go on from where they were", () => {
  const page = loadPage({ random: () => 1 });
  waits(page, 3);
  page.ws().onclose();
  assert.equal(page.timers[0].ms, 8000);
  page.focus();
  assert.equal(page.sockets.length, 5, "a new socket at once");
  assert.equal(page.timers.length, 0, "and the waiting timer is gone");
  assert.deepEqual(waits(page, 1), [16000], "the count did not start over");
});

test("a hidden tab does not retry; shown again, it connects at once", () => {
  const page = loadPage({ random: () => 1, stamp: '"1f-3"' });
  const { sockets, timers, hide, show } = page;
  waits(page, 3);
  hide();
  page.ws().onclose();
  assert.equal(timers.length, 0, "no retry is scheduled while hidden");
  page.focus();
  page.online();
  assert.equal(sockets.length, 4, "no sign makes a hidden tab try");
  show();
  assert.equal(sockets.length, 5, "shown: a new socket at once");
  assert.equal(sockets[4].url, "ws://localhost/@oj-start/hmr?g=1f-3");
});

test("a hidden tab spends none of its tries: a tab that gave up while hidden for long still gets them all once shown", () => {
  const page = loadPage({ random: () => 1 });
  page.hide();
  for (let i = 0; i < 30; i++) page.ws().onclose();
  page.show();
  const seen = waits(page, 17);
  assert.deepEqual(seen.slice(0, 6), [1000, 2000, 4000, 8000, 16000, 30000]);
  assert.equal(seen.length, 17);
  page.ws().onclose();
  assert.equal(page.timers.length, 0, "then it gives up");
});

test("a retry that comes due while the tab is hidden waits until it is shown", () => {
  const { ws, sockets, timers, hide, show } = loadPage();
  ws().onclose();
  hide();
  timers.splice(0).forEach((fn) => fn());
  assert.equal(sockets.length, 1, "hidden when it came due: no try");
  hide();
  assert.equal(sockets.length, 1);
  show();
  assert.equal(sockets.length, 2);
  show();
  assert.equal(sockets.length, 2, "once");
});

test("a retry parked in a hidden tab runs when a frozen page resumes, with no visibilitychange", () => {
  const { ws, sockets, page, hide, resume } = loadPage();
  hide();
  ws().onclose();
  page.document.visibilityState = "visible";
  resume();
  assert.equal(sockets.length, 2);
});

test("a socket that opens starts the waits over: a restarted server is back within a second", () => {
  const page = loadPage({ random: () => 1 });
  assert.deepEqual(waits(page, 4), [1000, 2000, 4000, 8000]);
  page.open();
  assert.deepEqual(waits(page, 2), [1000, 2000]);
});

test("a retry parked in a hidden tab gives way to the back/forward cache's own connect", () => {
  const { ws, sockets, pagehide, pageshow, hide, show } = loadPage();
  hide();
  ws().onclose();
  pagehide(true);
  pageshow(true);
  assert.equal(sockets.length, 2, "restored, it connects");
  show();
  assert.equal(sockets.length, 2, "and the parked retry is gone");
});

// Cases from Phoenix's socket tests (heartbeatTimeout, visibilitychange and
// resume) and engine.io's, applied to this client.

test("a dead socket is dropped once: every trigger after it leaves the replacement alone", () => {
  const { open, sockets, clock, advanceTo, tick, visible, resume, online } = loadPage({ ping: 1000 });
  open();
  advanceTo(3500);
  assert.equal(sockets.length, 2);
  // Phoenix's "closes the connection only once": the tab shows, resumes,
  // the network returns and the watchdog ticks, all before the new socket opens.
  clock.now = 3600;
  visible();
  resume();
  online();
  tick();
  assert.equal(sockets.length, 2, "the replacement, still connecting, is kept");
  assert.equal(sockets[0].closedWith[1], "oj: no word from the dev server in 3000ms");
});

test("resume and visibilitychange both firing keep the socket the first one opened", () => {
  // Phoenix: "keeps the new connection when visibilitychange follows resume".
  const { open, sockets, clock, resume, visible } = loadPage({ ping: 1000 });
  open();
  clock.now = 60000;
  resume(); // the grace, after a freeze
  clock.now = 62100;
  resume();
  assert.equal(sockets.length, 2);
  visible();
  assert.equal(sockets.length, 2, "visibilitychange right after does not replace it again");
});

test("a closed socket waiting for its retry is left to it: the watchdog opens no second one", () => {
  // Phoenix: "does not let the scheduled reconnect replace a connection created by connect".
  const { open, sockets, advanceTo, timers } = loadPage({ ping: 1000 });
  open();
  sockets[0].readyState = 3;
  sockets[0].onclose();
  assert.equal(timers.length, 1, "the close scheduled its retry");
  advanceTo(10000);
  assert.equal(sockets.length, 1, "nothing to replace: the retry owns the reconnect");
  timers.shift()();
  assert.equal(sockets.length, 2);
});

test("the replacement's own silence is timed from when it was opened, not from the old socket's last frame", () => {
  const { open, sockets, clock, tick, advanceTo } = loadPage({ ping: 1000 });
  open();
  advanceTo(3500);
  assert.equal(sockets.length, 2);
  open();
  // Its deadline runs from 3500.
  clock.now = 6400;
  tick();
  assert.equal(sockets.length, 2);
  clock.now = 6600;
  tick();
  assert.equal(sockets.length, 3);
});

// A hot update's new stylesheet is a link this client adds. Under a policy
// that names a nonce (`style-src 'nonce-..'`) the link needs it, as the tags
// Vite's client creates take the one in `<meta property="csp-nonce">`
// (client.ts `updateStyle`, overlay.ts `cspNonce`); a Start document has no
// such meta unless the app writes one, so the nonce the server gave this
// client's own tag stands in.
const SHEET = { type: "oj:css", relink: false, add: ["/@oj-start/fs/app/src/new.css"] };
const linked = async (elements) => {
  const page = loadPage({ elements });
  page.open();
  await page.receive(SHEET);
  assert.equal(page.added.length, 1);
  const [link] = page.added;
  assert.equal(link.tag, "link");
  assert.equal(link.rel, "stylesheet");
  assert.equal(link.href, "/@oj-start/fs/app/src/new.css");
  return link.attrs;
};

test("a stylesheet link added for a hot update carries the document's nonce", async () => {
  const OWN = 'script[src*="/@oj-start/live-reload.js"]';
  const META = "meta[property=csp-nonce]";
  // No nonce anywhere: a link without one, as before.
  assert.deepEqual(await linked({}), {});
  // The nonce of this client's own tag (hidden from the attribute once the
  // document is parsed, so read as the property).
  assert.deepEqual(await linked({ [OWN]: { nonce: "tag-nonce" } }), { nonce: "tag-nonce" });
  // Vite's meta names it first, as an attribute or as the property.
  assert.deepEqual(await linked({ [META]: { nonce: "meta-nonce" }, [OWN]: { nonce: "tag-nonce" } }), {
    nonce: "meta-nonce",
  });
  assert.deepEqual(await linked({ [META]: { attrs: { nonce: "meta-attr" } } }), { nonce: "meta-attr" });
  // A tag without a nonce (no policy) gives none.
  assert.deepEqual(await linked({ [OWN]: {} }), {});
});

test("an import() answered for another run's page reloads it through the behind guard: once per stamp", () => {
  const storage = new Map();
  const reloads = (stamp) => {
    const { bus, log } = loadPage({ stamp, storage });
    const reloaded = bus.reloadBehind();
    return [reloaded, reloadsIn(log)];
  };
  assert.deepEqual(reloads('"1f-4"'), [true, 1]);
  // The reload served the same document again (a cache): it stops there.
  assert.deepEqual(reloads('"1f-4"'), [false, 0]);
  assert.deepEqual(reloads('"20-0"'), [true, 1]);
  // The socket's own behind frame shares the guard.
  const { open, receive, log } = loadPage({ stamp: '"20-0"', storage });
  open();
  log.length = 0;
  return receive({ type: "oj:behind" }).then(() => assert.equal(reloadsIn(log), 0));
});

// The reload takes as long as the server takes to answer it, and the
// document runs on until then: a route's second chunk is answered with the
// same word as its first, and the socket may be told too.
test("a page reloading for being behind keeps its later import()s waiting, and does not reload again", async () => {
  const storage = new Map();
  const { bus, open, receive, log, warned } = loadPage({ stamp: '"1f-4"', storage });
  assert.equal(bus.reloadBehind(), true);
  assert.equal(reloadsIn(log), 1);
  // Another import() of the same document: it waits with the first.
  assert.equal(bus.reloadBehind(), true, "rejected while the document was on its way out");
  open();
  await receive({ type: "oj:behind" });
  assert.equal(reloadsIn(log), 1, "one reload");
  assert.deepEqual(warned, [], "nothing served this document again");
  // The document that comes back under the same stamp is the cache's.
  const again = loadPage({ stamp: '"1f-4"', storage });
  assert.equal(again.bus.reloadBehind(), false);
  assert.equal(again.warned.length, 1);
});

test("a page told it is behind by its socket keeps the import()s it makes meanwhile waiting", async () => {
  const { bus, open, receive, log, warned } = loadPage({ stamp: '"1f-4"' });
  open();
  log.length = 0;
  await receive({ type: "oj:behind" });
  assert.equal(reloadsIn(log), 1);
  assert.equal(bus.reloadBehind(), true);
  assert.equal(reloadsIn(log), 1);
  assert.deepEqual(warned, []);
});

test("an uncaught failed import of a hot update or of the answer to an import() is no chunk gone from the server", async () => {
  for (const url of [
    "http://localhost/@oj-start/hmr/lazy?id=%2Fapp%2Fsrc%2Fa.ts%3Frolldown-lazy%3D1&clientId=c1&n=1",
    "http://localhost/@oj-start/hmr/hmr_patch_3.js",
  ]) {
    const page = loadPage({ stamp: '"1f-4"' });
    await page.rejected(new TypeError(`Failed to fetch dynamically imported module: ${url}`));
    assert.equal(reloadsIn(page.log), 0, url);
  }
});

// The client re-links each sheet for every hot edit, and a gate's flush sends
// the frames it held back to back: 12 frames within 110 ms, before any of
// the new links has loaded.
const burst = async ({ clock, receive }, frames = 12) => {
  for (let i = 0; i < frames; i++) {
    clock.now = 1000 + i * 10;
    await receive({ type: "oj:css", add: [], change: i + 1 });
  }
};
const hrefs = (links) => links.map((el) => el.href);

test("a burst of css frames keeps one new link loading per sheet, and ends on the newest sheet", async () => {
  const page = loadPage({
    sheets: ["http://localhost/app.css", "http://localhost/fonts.css", "https://cdn.example/lib.css"],
  });
  page.open();
  await burst(page);
  // The cross-origin sheet is left alone; each of the others is loading one
  // new link, whatever the number of frames.
  assert.equal(page.links.length, 5);
  assert.deepEqual(page.requested, ["http://localhost/app.css?t=1000", "http://localhost/fonts.css?t=1000"]);
  // They load: the frames that came meanwhile ask once more, for the sheet
  // as it is after the last of them.
  page.clock.now = 2000;
  page.settleSheets("load");
  assert.equal(page.links.length, 5);
  assert.deepEqual(page.requested.slice(2), ["http://localhost/app.css?t=2000", "http://localhost/fonts.css?t=2000"]);
  page.settleSheets("load");
  assert.deepEqual(hrefs(page.links), [
    "http://localhost/app.css?t=2000",
    "http://localhost/fonts.css?t=2000",
    "https://cdn.example/lib.css",
  ]);
  assert.equal(page.requested.length, 4);
});

test("a new link that fails to load, or that the page takes out, does not leave its sheet waiting", async () => {
  const page = loadPage({ sheets: ["http://localhost/app.css"] });
  page.open();
  page.clock.now = 1000;
  await page.receive({ type: "oj:css", add: [], change: 1 });
  // It fails: as in Vite's swap, the old link goes, and the next frame
  // re-links the failed one.
  page.settleSheets("error");
  assert.deepEqual(hrefs(page.links), ["http://localhost/app.css?t=1000"]);
  page.clock.now = 2000;
  await page.receive({ type: "oj:css", add: [], change: 2 });
  assert.deepEqual(page.requested, ["http://localhost/app.css?t=1000", "http://localhost/app.css?t=2000"]);
  page.settleSheets("load");
  assert.deepEqual(hrefs(page.links), ["http://localhost/app.css?t=2000"]);
  // The page takes the loading link out (a router swapping the head's tags):
  // it never loads, and the next frame re-links the sheet it was to replace.
  page.clock.now = 3000;
  await page.receive({ type: "oj:css", add: [], change: 3 });
  const taken = page.links[1];
  taken.remove();
  // Should it still load, the sheet it was to replace stays.
  taken.on.load.forEach((fn) => fn());
  assert.deepEqual(hrefs(page.links), ["http://localhost/app.css?t=2000"]);
  page.clock.now = 4000;
  await page.receive({ type: "oj:css", add: [], change: 4 });
  assert.deepEqual(page.requested.slice(2), ["http://localhost/app.css?t=3000", "http://localhost/app.css?t=4000"]);
  page.settleSheets("load");
  assert.deepEqual(hrefs(page.links), ["http://localhost/app.css?t=4000"]);
});

test("a disabled sheet is not re-linked, so it refreshes once the page enables it", async () => {
  const page = loadPage({ sheets: ["http://localhost/dark.css"] });
  page.open();
  page.links[0].disabled = true;
  page.clock.now = 1000;
  await page.receive({ type: "oj:css", add: [], change: 1 });
  page.settleSheets("load");
  assert.deepEqual(page.requested, []);
  page.links[0].disabled = false;
  page.clock.now = 2000;
  await page.receive({ type: "oj:css", add: [], change: 2 });
  page.settleSheets("load");
  assert.deepEqual(hrefs(page.links), ["http://localhost/dark.css?t=2000"]);
});

test("a frame that comes while a new link loads counts when the page took the old link out", async () => {
  const page = loadPage({ sheets: ["http://localhost/app.css"] });
  page.open();
  page.clock.now = 1000;
  await page.receive({ type: "oj:css", add: [], change: 1 });
  // The page drops the link being replaced (a router swapping the head's
  // tags) and a second frame comes before the new one has loaded.
  page.links[0].remove();
  page.clock.now = 2000;
  await page.receive({ type: "oj:css", add: [], change: 2 });
  assert.deepEqual(page.requested, ["http://localhost/app.css?t=1000"]);
  page.clock.now = 3000;
  page.settleSheets("load");
  assert.deepEqual(page.requested.slice(1), ["http://localhost/app.css?t=3000"], "the second frame's refresh");
  page.settleSheets("load");
  assert.deepEqual(hrefs(page.links), ["http://localhost/app.css?t=3000"]);
});

test("a new link the page took out and put back does not stay beside the one that replaced it", async () => {
  const page = loadPage({ sheets: ["http://localhost/app.css"] });
  page.open();
  page.clock.now = 1000;
  await page.receive({ type: "oj:css", add: [], change: 1 });
  const taken = page.links[1];
  taken.remove();
  page.clock.now = 2000;
  await page.receive({ type: "oj:css", add: [], change: 2 });
  // The page puts the first new link back, and it loads before the second.
  page.links[0].after(taken);
  taken.on.load.forEach((fn) => fn());
  assert.deepEqual(hrefs(page.links), ["http://localhost/app.css", "http://localhost/app.css?t=2000"]);
  page.settleSheets("load");
  assert.deepEqual(hrefs(page.links), ["http://localhost/app.css?t=2000"]);
});

// The dev client beside this one (client.js): custom frames reach its
// listeners through `bus.onCustom`, are kept for it while it loads, and are
// let go when it cannot load.
test("a custom frame reaches the dev client's onCustom and the page's hot.on listeners", async () => {
  const { bus, log, open, receive } = loadPage();
  open();
  log.length = 0;
  bus.onCustom = (event, data) => log.push(["custom", event, data && { ...data }]);
  await receive({ type: "custom", event: "oj:execute", data: { request_id: "r1", code: "return 1" } });
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    ["custom", "oj:execute", { request_id: "r1", code: "return 1" }],
    ["notify", "oj:execute", { request_id: "r1", code: "return 1" }],
  ]);
});

test("a dev client listener that throws does not cost the page's own listeners the frame", async () => {
  const { bus, log, open, receive } = loadPage();
  open();
  log.length = 0;
  bus.onCustom = () => {
    throw new Error("listener broke");
  };
  await receive({ type: "custom", event: "app:pong", data: { n: 3 } });
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [["notify", "app:pong", { n: 3 }]]);
});

test("custom frames wait for the dev client in a backlog of at most 100", async () => {
  const { bus, open, receive } = loadPage();
  open();
  // The harness has no module loader, so the import has failed by now; put the
  // page back to "still loading it".
  await new Promise((r) => setImmediate(r));
  bus.onCustom = undefined;
  bus.customBacklog = undefined;
  for (let i = 0; i < 101; i++) await receive({ type: "custom", event: "app:n", data: i });
  assert.equal(bus.customBacklog.length, 100);
  // Arrays of the page's realm: compared by their JSON, as the rest of this file does.
  assert.deepEqual(JSON.parse(JSON.stringify(bus.customBacklog[0])), ["app:n", 0]);
  assert.deepEqual(JSON.parse(JSON.stringify(bus.customBacklog[99])), ["app:n", 99]);
  // The dev client arrives and takes the backlog (client.js drains it).
  const taken = bus.customBacklog.splice(0);
  bus.onCustom = () => {};
  assert.equal(taken.length, 100);
  await receive({ type: "custom", event: "app:n", data: 101 });
  assert.equal(bus.customBacklog.length, 0);
});

test("a dev client that cannot load leaves no backlog and takes no frames", async () => {
  // In this harness the dynamic import rejects (no module loader): the
  // failure path runs, as it does for a page the dev client never reaches.
  const { bus, log, open, receive } = loadPage();
  open();
  await new Promise((r) => setImmediate(r));
  assert.equal(typeof bus.onCustom, "function");
  assert.equal(bus.customBacklog.length, 0);
  log.length = 0;
  await receive({ type: "custom", event: "app:pong", data: { n: 4 } });
  assert.equal(bus.customBacklog.length, 0);
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [["notify", "app:pong", { n: 4 }]]);
});

test("a worker-rendered document leaves the socket to the dev client: nothing imported, frames to no one, at once", () => {
  // The tag's mark (`data-oj-hmr="page"`) says the page runs the client
  // module graph on the dev client's own socket. The decision is made as
  // this script runs, with no import to wait for: `onCustom` is the no-op
  // before any microtask, where a failed import would set it only later.
  const { bus } = loadPage({
    elements: { 'script[src*="/@oj-start/live-reload.js"]': { attrs: { "data-oj-hmr": "page" } } },
  });
  assert.equal(typeof bus.onCustom, "function");
  assert.deepEqual(JSON.parse(JSON.stringify(bus.customBacklog)), []);
});

test("a marked tag's socket dials with hmr=page, an unmarked one's does not", () => {
  // The server reads `hmr=page` off the dial and counts no viewer for it:
  // the dev client's own socket is that page's.
  const marked = loadPage({
    elements: { 'script[src*="/@oj-start/live-reload.js"]': { attrs: { "data-oj-hmr": "page" } } },
  });
  assert.match(marked.url, /\/@oj-start\/hmr\?.*\bhmr=page\b/);
  const plain = loadPage({
    elements: { 'script[src*="/@oj-start/live-reload.js"]': { attrs: {} } },
  });
  assert.doesNotMatch(plain.url, /hmr=page/);
});

test("a frame the dev client left in the outbox before this script ran goes out once the socket opens, after oj:client", () => {
  const frame = {
    type: "custom",
    event: "vite:forward-console",
    data: { type: "log", data: { level: "error", message: "early" } },
  };
  const { log, open } = loadPage({ bus: { outbox: [frame] } });
  assert.deepEqual(log, []);
  open();
  assert.deepEqual(JSON.parse(JSON.stringify(log)), [
    ["send", { type: "oj:client", id: "c1" }],
    ["send", frame],
  ]);
});
