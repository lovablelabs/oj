// SPDX-License-Identifier: MIT

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { asset } from "./harness.mjs";

// The SPA client (/@oj/client.js) as oj serves it, the shared socket watchdog
// ahead of it, in a page with stub sockets and timers. The watchdog's own
// rules (the grace, resume, the network coming back) are covered through the
// Start client in start-live-reload.test.mjs; these cover what this client
// does with a socket the watchdog drops. `clock.now` is what Date.now reads.
function loadPage({
  ping = 0,
  hostname = "app.test",
  hmrHost = null,
  worker = false,
  forwardConsole = '{"enabled":false}',
  // The urls of the document's stylesheet links, in document order.
  sheets = [],
  // Whether the dev server answers the page's poll for a restart.
  answers = true,
  // What the page's Math.random returns.
  random = Math.random,
} = {}) {
  const log = [];
  // The document's stylesheet links, in order, each with its load and error
  // listeners.
  const links = [];
  const link = (href) => {
    const el = { rel: "stylesheet", href, isConnected: false, on: {} };
    el.addEventListener = (type, fn) => (el.on[type] ??= []).push(fn);
    el.cloneNode = () => link(el.href);
    el.after = (next) => {
      // The browser resolves the href a script sets against the page.
      next.href = new URL(next.href, `http://${hostname}/`).href;
      links.splice(links.indexOf(el) + 1, 0, next);
      next.isConnected = true;
    };
    el.remove = () => {
      const i = links.indexOf(el);
      if (i >= 0) links.splice(i, 1);
      el.isConnected = false;
    };
    return el;
  };
  for (const href of sheets) links.push(Object.assign(link(href), { isConnected: true }));
  const docListeners = {};
  const listeners = {};
  const sockets = [];
  const timers = [];
  const intervals = [];
  const clock = { now: 0 };
  const said = [];
  class WebSocket {
    static OPEN = 1;
    constructor(url) {
      this.url = url;
      this.readyState = 0;
      this.listeners = {};
      sockets.push(this);
    }
    addEventListener(type, fn) {
      (this.listeners[type] ??= []).push(fn);
    }
    emit(type, event = {}) {
      if (type === "open") this.readyState = 1;
      if (type === "close") this.readyState = 3;
      for (const fn of this.listeners[type] ?? []) fn(event);
    }
    send(text) {
      log.push(["send", text]);
    }
    close(code, reason) {
      this.readyState = 2;
      this.closedWith = [code, reason];
      log.push(["close", sockets.indexOf(this)]);
    }
  }
  const page = {
    WebSocket,
    URL,
    console: { error() {}, debug() {}, warn() {}, log: (line) => said.push(line) },
    location: { protocol: "http:", host: hostname, hostname, port: "", reload: () => log.push(["reload"]) },
    document: {
      visibilityState: "visible",
      querySelectorAll: (sel) => (sel === "link[rel=stylesheet]" ? links.slice() : []),
      addEventListener: (type, fn) => (docListeners[type] ??= []).push(fn),
    },
    addEventListener: (type, fn) => (listeners[type] ??= []).push(fn),
    fetch: async () => {
      log.push(["poll"]);
      if (!answers) throw new TypeError("Failed to fetch");
      return {};
    },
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
    clearTimeout: (timer) => {
      const i = timers.indexOf(timer);
      if (i >= 0) timers.splice(i, 1);
    },
    setInterval: (fn, ms) => intervals.push({ fn, ms }),
  };
  page.window = { addEventListener() {} };
  if (worker) delete page.document;
  page.globalThis = page;
  vm.createContext(page);
  const client = readFileSync(asset("client.js"), "utf8")
    .replace(/^export /gm, "")
    .replace("import.meta.url", '"http://app.test/@oj/client.js"')
    .replaceAll("__HMR_PROTOCOL__", "null")
    .replaceAll("__HMR_HOSTNAME__", JSON.stringify(hmrHost))
    .replaceAll("__HMR_PORT__", "null")
    .replaceAll("__HMR_PATH__", '"/__ws"')
    .replaceAll("__HMR_ENABLE_OVERLAY__", "true")
    .replaceAll("__WS_TOKEN__", '"tok"')
    .replaceAll("__FORWARD_CONSOLE__", forwardConsole)
    .replaceAll("__OJ_PING_MS__", String(ping));
  vm.runInContext(readFileSync(asset("socket-watchdog.js"), "utf8") + client, page);
  const ws = () => sockets[sockets.length - 1];
  // Time passes as on a running page: each interval fires on its schedule.
  const advanceTo = (to) => {
    const due = intervals.map((iv) => ({ ...iv, next: iv.ms }));
    for (;;) {
      const next = due.filter((d) => d.next <= to).sort((a, b) => a.next - b.next)[0];
      if (!next) break;
      clock.now = Math.max(clock.now, next.next);
      next.next += next.ms;
      next.fn();
    }
    clock.now = to;
  };
  const settle = () => new Promise((r) => setImmediate(r));
  const fire = (type) => (listeners[type] ?? []).forEach((fn) => fn({}));
  const fireDoc = (type) => (docListeners[type] ?? []).forEach((fn) => fn({}));
  const hide = () => {
    page.document.visibilityState = "hidden";
    fireDoc("visibilitychange");
  };
  const show = () => {
    page.document.visibilityState = "visible";
    fireDoc("visibilitychange");
  };
  return {
    page,
    log,
    sockets,
    ws,
    timers,
    intervals,
    clock,
    said,
    advanceTo,
    settle,
    fire,
    fireDoc,
    hide,
    show,
    // The dev server answers the page's poll from now on.
    answer: () => (answers = true),
    links,
  };
}

const PING = '{"type":"ping"}';

test("a socket silent past the deadline is dropped, and the page reloads once the server answers", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  // 1000ms pings: 2 * 1000 + 1000 = 3000ms deadline.
  page.advanceTo(3000);
  assert.deepEqual(page.log, [], "not before the deadline");
  page.advanceTo(3500);
  await page.settle();
  assert.deepEqual(page.sockets[0].closedWith, [1000, "oj: no word from the dev server in 3000ms"]);
  assert.ok(page.said.includes("[oj] no word from the dev server in 3000ms; reconnecting"));
  assert.deepEqual(
    page.log,
    [["poll"], ["close", 0], ["reload"]],
    "it missed whatever changed: it reloads, as Vite does",
  );
});

// A Start app's dev server says on this channel what its pages were told on
// Start's own socket, for a tool that reads it. A page on this client (a
// harness page beside a Start app) runs the client module graph, not the
// bundle those frames are about.
test("frames about a Start app's bundle pages are not this page's", async () => {
  const page = loadPage();
  page.ws().emit("open");
  page.ws().emit("message", { data: '{"type":"full-reload","path":"*","ojStart":true}' });
  page.ws().emit("message", {
    data: '{"type":"update","ojStart":true,"updates":[{"type":"js-update","path":"/src/a.tsx","acceptedPath":"/src/a.tsx","timestamp":1}]}',
  });
  await page.settle();
  assert.deepEqual(page.log, [], "no reload, no re-import");
  page.ws().emit("message", { data: '{"type":"full-reload","path":"*"}' });
  await page.settle();
  assert.deepEqual(page.log, [["reload"]], "the graph's own reload is still the page's");
});

test("the server's pings keep an idle socket", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  for (let t = 1000; t <= 20000; t += 1000) {
    page.advanceTo(t);
    page.ws().emit("message", { data: PING });
  }
  await page.settle();
  assert.equal(page.sockets.length, 1);
  assert.deepEqual(page.log, []);
});

test("the dropped socket's late close and frames are no longer the page's", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.advanceTo(3500);
  await page.settle();
  page.sockets[0].emit("message", { data: JSON.stringify({ type: "full-reload" }) });
  page.sockets[0].emit("close");
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]], "one recovery, no second reload");
});

test("a socket stuck connecting past the deadline is retried", async () => {
  const page = loadPage({ ping: 1000 });
  page.advanceTo(3500);
  await page.settle();
  assert.deepEqual(page.log, [["close", 0]], "never connected: nothing to reload onto");
  assert.equal(page.timers.length, 1);
  page.timers.shift()();
  assert.equal(page.sockets.length, 2, "a new socket after the first retry");
});

test("a socket that closes still reloads the page once the server answers", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.ws().emit("close");
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["reload"]]);
});

// Retries back off (socket-watchdog.js, ojSocketRetry): the Start client's
// tests cover the schedule; these cover this client's two loops.

test("a socket that never opened is retried after 1s, then twice as long after each failed try", () => {
  const page = loadPage({ random: () => 1 });
  const seen = [];
  for (let i = 0; i < 7; i++) {
    page.ws().emit("close");
    seen.push(page.timers[0].ms);
    page.timers.splice(0).forEach((fn) => fn());
  }
  assert.deepEqual(seen, [1000, 2000, 4000, 8000, 16000, 30000, 30000]);
  assert.equal(page.sockets.length, 8);
});

test("a socket that never opened is not retried while the tab is hidden", () => {
  const page = loadPage();
  page.hide();
  page.ws().emit("close");
  assert.equal(page.timers.length, 0);
  page.show();
  assert.equal(page.sockets.length, 2, "shown: a new socket at once");
});

test("the poll for a restarted server backs off, and stops while the tab is hidden", async () => {
  const page = loadPage({ answers: false, random: () => 1 });
  page.ws().emit("open");
  page.ws().emit("close");
  await page.settle();
  assert.deepEqual(page.log, [["poll"]], "the first poll goes out at once");
  const seen = [];
  for (let i = 0; i < 6; i++) {
    seen.push(page.timers[0].ms);
    page.timers.splice(0).forEach((fn) => fn());
    await page.settle();
  }
  assert.deepEqual(seen, [1000, 2000, 4000, 8000, 16000, 30000]);
  assert.equal(page.log.length, 7);
  page.hide();
  page.timers.splice(0).forEach((fn) => fn());
  await page.settle();
  assert.equal(page.log.length, 7, "hidden when it came due: no poll");
  assert.equal(page.timers.length, 0);
  page.answer();
  page.show();
  await page.settle();
  assert.deepEqual(page.log.slice(7), [["poll"], ["reload"]], "shown: it polls at once, and reloads on the answer");
});

test("the poll for a restarted server gives up after 17 tries; focus polls once, and reloads on the answer", async () => {
  const page = loadPage({ answers: false, random: () => 1 });
  page.ws().emit("open");
  page.ws().emit("close");
  await page.settle();
  for (let i = 0; i < 17; i++) {
    page.timers.splice(0).forEach((fn) => fn());
    await page.settle();
  }
  assert.equal(page.log.length, 18, "the first poll and 17 retries");
  assert.equal(page.timers.length, 0, "then none");
  page.fire("focus");
  await page.settle();
  assert.equal(page.log.length, 19, "focus: one poll");
  assert.equal(page.timers.length, 0, "it failed: given up again");
  page.answer();
  page.fire("focus");
  await page.settle();
  assert.deepEqual(page.log.slice(19), [["poll"], ["reload"]]);
});

test("a socket that opens starts the waits over: the poll after its loss waits from 1s", async () => {
  const page = loadPage({ answers: false, random: () => 1 });
  for (let i = 0; i < 3; i++) {
    page.ws().emit("close");
    page.timers.splice(0).forEach((fn) => fn());
  }
  page.ws().emit("open");
  page.ws().emit("close");
  await page.settle();
  assert.deepEqual(page.log, [["poll"]]);
  assert.equal(page.timers[0].ms, 1000);
});

test("with no keepalive interval there is no watchdog", async () => {
  const page = loadPage({ ping: 0 });
  page.ws().emit("open");
  assert.equal(page.intervals.length, 0);
  page.advanceTo(10 * 60 * 1000);
  await page.settle();
  assert.deepEqual(page.log, []);
});

test("each interval's ping keeps the socket: replaced only past two pings and one more", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.advanceTo(2000);
  page.ws().emit("message", { data: PING });
  // Heard at 2000: the deadline runs to 5000.
  page.advanceTo(5000);
  await page.settle();
  assert.deepEqual(page.log, []);
  page.advanceTo(5500);
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

test("any frame counts, not only pings", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  for (let t = 2500; t <= 20000; t += 2500) {
    page.advanceTo(t);
    page.ws().emit("message", { data: JSON.stringify({ type: "connected" }) });
  }
  await page.settle();
  assert.deepEqual(page.log, []);
});

test("a frame that is not JSON still counts", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  for (let t = 2500; t <= 20000; t += 2500) {
    page.advanceTo(t);
    page.ws().emit("message", { data: "not json" });
  }
  await page.settle();
  assert.deepEqual(page.log, []);
});

test("a page that was itself stopped gives its socket one more ping, and keeps one that is heard", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  // Stopped for a minute (a breakpoint, a sleeping laptop): no tick ran.
  page.clock.now = 60000;
  page.fireDoc("resume");
  await page.settle();
  assert.deepEqual(page.log, [], "the stop is the page's, not the socket's");
  page.ws().emit("message", { data: PING });
  // Heard at 60000: kept to its deadline, 63000.
  page.advanceTo(62900);
  await page.settle();
  assert.deepEqual(page.log, []);
  assert.equal(page.sockets.length, 1);
});

test("after a stop, a socket still silent once its grace runs out is dropped", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.clock.now = 60000;
  page.fireDoc("resume");
  // The grace: one more ping and a second.
  page.clock.now = 61900;
  page.fireDoc("resume");
  await page.settle();
  assert.deepEqual(page.log, []);
  page.clock.now = 62100;
  page.fireDoc("resume");
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

test("a tab coming back checks at once instead of at the next tick", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.advanceTo(3000);
  // Silent past the deadline between two ticks.
  page.clock.now = 3200;
  page.fireDoc("visibilitychange");
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

test("the network coming back drops a remote dev server's socket at once, silent or not", async () => {
  const page = loadPage({ ping: 1000, hostname: "box.dev.example" });
  page.ws().emit("open");
  page.fire("online");
  await page.settle();
  assert.deepEqual(page.sockets[0].closedWith, [1000, "oj: the network came back"]);
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

for (const hostname of [
  "localhost",
  "app.localhost",
  "127.0.0.1",
  "127.1.2.3",
  "[::1]",
  "[::ffff:127.0.0.1]",
  "0.0.0.0",
  "[::]",
]) {
  test(`a dev server on this machine (${hostname}) keeps its socket when the network comes back`, async () => {
    const page = loadPage({ ping: 1000, hostname });
    page.ws().emit("open");
    page.fire("online");
    await page.settle();
    assert.deepEqual(page.log, []);
    assert.equal(page.sockets.length, 1);
  });
}

test("a dropped socket that opens late is not the page's: it neither counts as connected nor gets the queued frames", async () => {
  const page = loadPage({ ping: 1000 });
  // Stuck connecting past the deadline: dropped, a retry scheduled.
  page.advanceTo(3500);
  await page.settle();
  page.sockets[0].emit("open");
  page.timers.shift()();
  // The retry's socket closes: had the late open counted, this would reload.
  page.ws().emit("close");
  await page.settle();
  assert.deepEqual(page.log, [["close", 0]]);
  assert.equal(page.timers.length, 1, "it retries again instead");
});

test("the replacement socket after a stuck connect gets its own deadline", async () => {
  const page = loadPage({ ping: 1000 });
  page.advanceTo(3500);
  await page.settle();
  page.timers.shift()();
  page.ws().emit("open");
  page.advanceTo(6000);
  await page.settle();
  assert.deepEqual(page.log, [["close", 0]], "heard when it opened: not yet past its deadline");
  page.advanceTo(8000);
  await page.settle();
  assert.deepEqual(page.log, [["close", 0], ["poll"], ["close", 1], ["reload"]]);
});

test("the watchdog checks every half interval, and never more often than every 250ms", () => {
  assert.equal(loadPage({ ping: 15000 }).intervals[0].ms, 7500);
  assert.equal(loadPage({ ping: 300 }).intervals[0].ms, 250);
});

test("the host the socket dials decides, not the page's: a remote page whose socket dials localhost keeps it", async () => {
  const page = loadPage({ ping: 1000, hostname: "box.dev.example", hmrHost: "localhost" });
  assert.match(page.ws().url, /^ws:\/\/localhost\//);
  page.ws().emit("open");
  page.fire("online");
  await page.settle();
  assert.deepEqual(page.log, []);
});

test("a local page whose socket dials a remote host drops it when the network comes back", async () => {
  const page = loadPage({ ping: 1000, hostname: "localhost", hmrHost: "hmr.dev.example" });
  page.ws().emit("open");
  page.fire("online");
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

// Cases from Phoenix's socket tests (heartbeatTimeout, visibilitychange and
// resume) and engine.io's, applied to this client.

test("a dead socket is dropped once: every trigger after it starts no second recovery", async () => {
  const page = loadPage({ ping: 1000, hostname: "box.dev.example" });
  page.ws().emit("open");
  page.advanceTo(3500);
  page.clock.now = 3600;
  page.fireDoc("visibilitychange");
  page.fireDoc("resume");
  page.fire("online");
  page.advanceTo(10000);
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]], "one close, one poll, one reload");
});

test("a socket the server closed is left to its own recovery: the watchdog starts no second one", async () => {
  // Phoenix: "does not let the scheduled reconnect replace a connection created by connect".
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.ws().emit("close");
  page.advanceTo(10000);
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["reload"]]);
});

test("a retry's socket stuck connecting is dropped too, and retried again", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("close"); // never opened: the first retry
  page.timers.shift()();
  page.advanceTo(3500);
  await page.settle();
  assert.deepEqual(page.log, [["close", 1]]);
  assert.equal(page.timers.length, 1);
});

test("a worker importing the client, with no document, still loads it and gets the watchdog", async () => {
  const page = loadPage({ ping: 1000, worker: true });
  assert.equal(page.intervals.length, 1);
  page.ws().emit("open");
  page.advanceTo(3500);
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

test("an IPv6-mapped address outside 127.0.0.0/8 is another host: its socket is dropped when the network comes back", async () => {
  const page = loadPage({ ping: 1000, hostname: "[::ffff:10.0.0.1]" });
  page.ws().emit("open");
  page.fire("online");
  await page.settle();
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

test("a message is never written into a socket past its deadline", async () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.advanceTo(3000);
  // Past the deadline before the next tick ran (a throttled timer).
  page.clock.now = 3400;
  page.page.createHotContext("/src/a.js").send("app:x", { n: 1 });
  await page.settle();
  assert.ok(!page.log.some((e) => e[0] === "send"), "nothing was sent into the dead socket");
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
});

test("a message within the deadline is sent", () => {
  const page = loadPage({ ping: 1000 });
  page.ws().emit("open");
  page.advanceTo(2000);
  page.page.createHotContext("/src/a.js").send("app:x", { n: 1 });
  assert.deepEqual(page.log, [["send", '{"type":"custom","event":"app:x","data":{"n":1}}']]);
});

test("forwarding console lines, the watchdog's own line does not loop back into the dead socket", async () => {
  const page = loadPage({
    ping: 1000,
    forwardConsole: '{"enabled":true,"unhandledErrors":false,"logLevels":["log"]}',
  });
  page.ws().emit("open");
  // The client's own "connected" line goes out while the socket is alive.
  const before = page.log.splice(0);
  assert.equal(before.length, 1);
  assert.match(before[0][1], /dev server connected/);
  page.advanceTo(3500);
  await page.settle();
  assert.ok(!page.log.some((e) => e[0] === "send"), "the line waits for a socket instead");
  assert.deepEqual(page.log, [["poll"], ["close", 0], ["reload"]]);
  // A loop would end only in a stack overflow the console wrapper swallows,
  // having printed the line once per frame.
  assert.equal(page.said.filter((line) => /no word from the dev server/.test(line)).length, 1);
});

// Vite's client marks a link outdated once a newer one is put after it, so
// the next update swaps the newer one. Each link goes when its replacement
// settles, and a burst that outruns the loads still ends on one link.
test("a burst of css updates for one sheet ends on one link, the newest", async () => {
  const page = loadPage({ sheets: ["http://app.test/src/app.css", "http://app.test/src/other.css"] });
  page.ws().emit("open");
  const update = (timestamp) =>
    page.ws().emit("message", {
      data: JSON.stringify({ type: "css-update", path: "/src/app.css", timestamp }),
    });
  const hrefs = () => page.links.map((el) => el.href);
  for (const t of [1, 2, 3]) update(t);
  await page.settle();
  // Each update swapped the link the one before it added.
  assert.deepEqual(hrefs(), [
    "http://app.test/src/app.css",
    "http://app.test/src/app.css?t=1",
    "http://app.test/src/app.css?t=2",
    "http://app.test/src/app.css?t=3",
    "http://app.test/src/other.css",
  ]);
  // The newest loads first. The links it replaces go with it, the ones
  // still loading among them, which a browser then tells nothing of.
  const [, first, , third] = page.links;
  third.on.load.forEach((fn) => fn());
  assert.deepEqual(hrefs(), ["http://app.test/src/app.css?t=3", "http://app.test/src/other.css"]);
  // Should one still be told, nothing changes.
  first.on.load.forEach((fn) => fn());
  assert.deepEqual(hrefs(), ["http://app.test/src/app.css?t=3", "http://app.test/src/other.css"]);
  assert.deepEqual(page.log, [], "no reload");
  // The next update swaps the link that stayed.
  update(4);
  await page.settle();
  page.links[1].on.load.forEach((fn) => fn());
  assert.deepEqual(hrefs(), ["http://app.test/src/app.css?t=4", "http://app.test/src/other.css"]);
  // The page takes a loading link out (a router swapping the head's tags):
  // it never loads, and the next update swaps the link it was to replace,
  // where finding none would reload the page.
  update(5);
  await page.settle();
  page.links[1].remove();
  update(6);
  await page.settle();
  assert.deepEqual(hrefs(), [
    "http://app.test/src/app.css?t=4",
    "http://app.test/src/app.css?t=6",
    "http://app.test/src/other.css",
  ]);
  page.links[1].on.load.forEach((fn) => fn());
  assert.deepEqual(hrefs(), ["http://app.test/src/app.css?t=6", "http://app.test/src/other.css"]);
  assert.deepEqual(page.log, [], "no reload");
});
