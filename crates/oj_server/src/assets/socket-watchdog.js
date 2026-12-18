// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

// The dev socket watchdog oj's dev clients share: the SPA client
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

// The way back after a lost socket, shared the same way. A close (or the
// watchdog's drop) used to set a timer for a second later, and that for as
// long as the page lived: a tab left open on a dev server gone for good (a
// server stopped for the night, a sandbox that went away) dialed it every
// second, hidden or not, since a timer set from a close handler is no timer
// chain, and a hidden tab only aligns it to the second (the once-a-minute
// throttling needs a chain of five). Now, as Phoenix does, and Vite's client
// after its first ping, a hidden page makes no attempt at all: the next
// comes when it is shown again. A visible page backs off from 1s, doubling
// to 5s, where Phoenix's and Socket.IO's delays stop growing too, from the
// second attempt on with Socket.IO's ±50% jitter (under the cap, as there)
// so pages lost together do not keep dialing together, and starts over once
// a connection opens. Any sign of the user (a key, a pointer, focus, the
// page shown or resumed, the network back) tries at once and starts the
// schedule over, as Next.js's client does on visible and online: a dev
// server restarted under someone's eyes is back as fast as it was. A key
// held down or a run of clicks makes one attempt a second at most, the
// rate the old timer made.
// `attempt` is the client's try: a connect, or whatever it does to find its
// server again.
function ojReconnectSchedule({ attempt }) {
  const hasDocument = typeof document !== "undefined";
  const hidden = () => hasDocument && document.visibilityState === "hidden";
  // The attempt scheduled, or deferred to the page being shown.
  let timer = null;
  let deferred = false;
  let tries = 0;
  // When the last attempt was made: none yet.
  let attemptedAt = -Infinity;
  const clear = () => {
    clearTimeout(timer);
    timer = null;
    deferred = false;
  };
  const go = () => {
    clear();
    if (hidden()) {
      deferred = true;
      return;
    }
    attemptedAt = Date.now();
    attempt();
  };
  const lost = () => {
    clear();
    if (hidden()) {
      deferred = true;
      return;
    }
    const delay = tries === 0 ? 1000 : Math.min(1000 * 2 ** tries * (0.5 + Math.random()), 5000);
    tries++;
    timer = setTimeout(go, delay);
  };
  const back = (event) => {
    if (timer == null && !deferred) return;
    if ((event && event.repeat) || Date.now() - attemptedAt < 1000) return;
    tries = 0;
    go();
  };
  if (hasDocument) {
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible") back();
    });
    document.addEventListener("resume", back);
    addEventListener("pageshow", back);
    addEventListener("focus", back);
    addEventListener("online", back);
    addEventListener("pointerdown", back, { capture: true, passive: true });
    addEventListener("keydown", back, { capture: true, passive: true });
  }
  return {
    lost,
    // An attempt at once (the watchdog's drop: the server may well be there),
    // unless the page is hidden, when it waits to be shown like any other.
    now: go,
    // A connection opened: the next loss starts from 1s again.
    opened: () => {
      tries = 0;
    },
    // Whatever connects by itself (a page restored from the cache) drops
    // the attempt scheduled before it.
    cancel: clear,
  };
}
