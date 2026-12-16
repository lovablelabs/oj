// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

// The dev socket watchdog and retry oj's dev clients share: the SPA client
// (/@oj/client.js) and the Start live-reload client. Kept free of either
// client's state: it asks for the page's current socket and hands a dead one
// back to `recover`, which detaches it and does whatever that client does
// after losing its socket.
//
// Liveness. The server sends every open socket a frame at least every
// `pingMs` (a ping when it has nothing else), and any frame shows the socket
// alive (`heard`). A connection dropped on the way without a close (a proxy
// or load balancer, a sleeping laptop) never fires `onclose`, so a socket
// that stays silent for `deadMs` is presumed dead and replaced, as Phoenix's
// heartbeat and Socket.IO's pingInterval + pingTimeout do. (The server's own
// deadline runs on the protocol's ping, which the browser answers without
// this script, so a page paused at a breakpoint keeps its socket.) 0: no
// keepalive, no watchdog.
function ojSocketWatchdog({ pingMs, socket, recover }) {
  const on = pingMs > 0;
  const deadMs = pingMs * 2 + Math.min(pingMs, 10000);
  let heardAt = Date.now();
  // Whether the socket already had its grace since it was last heard from
  // (see check).
  let graced = false;
  const heard = () => {
    heardAt = Date.now();
    graced = false;
  };
  // Drops the socket, open or still connecting. `recover` detaches its
  // handlers first: a close that arrives late must not start a second
  // reconnect. Said in the console and in the close, as Phoenix's "heartbeat
  // timeout": a page that stopped updating leaves a trace. The log comes
  // after `recover`: a client that forwards console lines over its socket
  // checks the deadline before sending, and must find the dead one gone.
  const replace = (why) => {
    const dead = socket();
    if (!dead || dead.readyState > 1) return;
    recover(dead);
    console.log("[oj] " + why + "; reconnecting");
    try {
      dead.close(1000, "oj: " + why);
    } catch {}
  };
  // The last time the watchdog ran. A run long after the one before means
  // this page, not its socket, was stopped (a breakpoint, an alert(), a
  // frozen or throttled tab, a sleeping laptop): frames may be waiting to be
  // delivered, and replacing the socket now would drop them. So the socket
  // gets one more ping's time (and a second) to be heard from, once; a
  // still-silent socket is replaced at the next check after that.
  let checkedAt = Date.now();
  const check = () => {
    if (!on) return;
    const now = Date.now();
    const stopped = now - checkedAt > deadMs;
    checkedAt = now;
    if (now - heardAt <= deadMs) return;
    if (stopped && !graced) {
      graced = true;
      heardAt = now - deadMs + pingMs + 1000;
      return;
    }
    replace("no word from the dev server in " + deadMs + "ms");
  };
  if (on) {
    setInterval(check, Math.max(250, Math.floor(pingMs / 2)));
    // A tab coming back (timers throttled while hidden): check now rather
    // than at the next tick. `resume` too, as Phoenix does: Chrome does not
    // reliably fire visibilitychange after a frozen page resumes
    // (https://issues.chromium.org/issues/547062449).
    // A worker that imports the client (Vite injects it wherever
    // `import.meta.hot` is used) has no document.
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", () => {
        if (document.visibilityState === "visible") check();
      });
      document.addEventListener("resume", check);
    }
    // The network came back: a socket from before it went (another network,
    // a new address) is dead whether or not it has been silent long enough
    // to tell. Socket.IO closes on "offline" for the same reason, and skips
    // a dev server on this machine, whose loopback socket survives.
    // Socket.IO asks the host its socket dials (`hostname !== "localhost"`),
    // not the page's: `server.hmr.host` can point the socket elsewhere.
    // This machine here is also localhost's subdomains (which browsers
    // resolve to loopback), 127.0.0.0/8, ::1, 127.0.0.0/8 mapped into IPv6
    // (which URL writes as ::ffff:7fXX:XXXX), and the unspecified addresses
    // 0.0.0.0 and :: (which browsers connect to this machine).
    const dials = () => {
      try {
        return new URL(socket().url).hostname;
      } catch {
        return location.hostname || "";
      }
    };
    const loopback = () =>
      /^(localhost|.+\.localhost|127(\.\d+){3}|0\.0\.0\.0|\[::1?\]|\[::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}\])$/i.test(
        dials(),
      );
    addEventListener("online", () => (loopback() ? check() : replace("the network came back")));
  }
  // `check` before a send: never into a socket already past its deadline, as
  // engine.io checks its ping timeout before a write (a throttled timer may
  // not have fired yet).
  return { heard, check };
}

// Retrying, shared the same way. A client that lost its socket asks `later`
// to run its next try: 1s after the loss, so a page sees a restarted dev
// server again within about a second, then twice as long after each try that
// fails, to 30s at most. Up to half of each wait is taken off at random, so
// the tabs of one server do not all try in step (Socket.IO's
// reconnectionDelay, reconnectionDelayMax and randomizationFactor). After
// `limit` tries the client gives up: 17 tries take about 5 minutes (3.3 to
// 6.5 with the random part), and a server still gone by then (a preview
// sandbox that stopped) is not coming back on its own. A hidden tab does not
// try: its try waits until the tab is shown again.
//
// A waiting try, or the try held by a client that gave up, runs at once on a
// sign that someone is back: the tab shown, focused, clicked or typed in, or
// restored from the back/forward cache, a frozen page resumed (Chrome does
// not reliably fire visibilitychange then), the network back, or an editor
// that embeds the page saying so ({ type: "oj:reconnect" } from the parent
// window). Each such sign costs a client that gave up a single try, except
// the page being shown again (shown or resumed), which starts the count over,
// as Phoenix's socket resets its reconnect timer then: the user is back, and
// a server that restarts meanwhile gets the whole schedule. A socket that
// opens starts it over too (`opened`). A worker has no document, so only the
// network coming back. `cancel`:
// a socket is opening by another way (live-reload.js's back/forward cache),
// so a waiting try would be a second one.
function ojSocketRetry(limit = 17) {
  const hidden = () => typeof document !== "undefined" && document.visibilityState === "hidden";
  let tries = 0;
  let timer = null;
  let pending = null;
  let gaveUp = false;
  const run = () => {
    timer = null;
    if (!pending || hidden()) return;
    const attempt = pending;
    pending = null;
    attempt();
  };
  const tryNow = () => {
    if (!pending || hidden()) return;
    clearTimeout(timer);
    run();
  };
  const shown = () => {
    if (!pending || hidden()) return;
    tries = 0;
    gaveUp = false;
    tryNow();
  };
  if (typeof document !== "undefined") {
    document.addEventListener("visibilitychange", shown);
    document.addEventListener("resume", shown);
    addEventListener("focus", tryNow);
    addEventListener("pointerdown", tryNow, { capture: true, passive: true });
    addEventListener("keydown", tryNow, { capture: true, passive: true });
    addEventListener("pageshow", tryNow);
    // From any origin: all it can do is start one try.
    addEventListener("message", (e) => {
      if (e.source === parent && e.data?.type === "oj:reconnect") tryNow();
    });
  }
  addEventListener("online", tryNow);
  return {
    later(attempt) {
      clearTimeout(timer);
      timer = null;
      pending = attempt;
      if (hidden()) return;
      if (tries >= limit) {
        if (!gaveUp) console.warn("[oj] the dev server did not answer; click or focus this page to try again");
        gaveUp = true;
        return;
      }
      const wait = Math.min(1000 * 2 ** tries++, 30000);
      timer = setTimeout(run, wait / 2 + (Math.random() * wait) / 2);
    },
    cancel() {
      clearTimeout(timer);
      timer = null;
      pending = null;
    },
    opened() {
      tries = 0;
      gaveUp = false;
    },
  };
}
