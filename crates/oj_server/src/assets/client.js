// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

const hotModules = new Map();

// Filled in by the server from `server.hmr` (Vite's clientInjections): JSON
// literals, `null` where the config is silent.
const hmrProtocol = __HMR_PROTOCOL__;
const hmrHostname = __HMR_HOSTNAME__;
const hmrPort = __HMR_PORT__;
const hmrPath = __HMR_PATH__;
const enableOverlay = __HMR_ENABLE_OVERLAY__;
const wsToken = __WS_TOKEN__;
// Vite 8's resolved `server.forwardConsole`: {enabled, unhandledErrors, logLevels}.
const forwardConsole = __FORWARD_CONSOLE__;

const customListeners = new Map();
// Each listener on its own, as Vite's notifyListeners settles them apart: one
// that throws costs the next one nothing.
function emit(event, data) {
  const set = customListeners.get(event);
  if (!set) return;
  for (const cb of [...set]) {
    try {
      cb(data);
    } catch (err) {
      console.error(`[oj] hot.on("${event}") listener:`, err);
    }
  }
}

export function createHotContext(ownerId) {
  const id = ownerId.split("?")[0];
  let mod = hotModules.get(id);
  if (mod) {
    mod.acceptCallbacks = [];
    mod.disposeCallbacks = [];
    mod.pruneCallbacks = [];
    if (mod.listeners) for (const [ev, cb] of mod.listeners) customListeners.get(ev)?.delete(cb);
    mod.listeners = [];
  } else {
    mod = {
      acceptCallbacks: [],
      disposeCallbacks: [],
      pruneCallbacks: [],
      data: {},
      listeners: [],
    };
    hotModules.set(id, mod);
  }
  const data = mod.data;
  return {
    data,
    accept(first, second) {
      // accept() / accept(cb): self-accepting. accept(dep, cb) / accept([deps], cb):
      // this module is the boundary for updates of those dependencies and the
      // callback receives the new dependency module(s), as in Vite.
      if (first === undefined || typeof first === "function") {
        mod.acceptCallbacks.push({ deps: [id], fn: first || (() => {}) });
        return;
      }
      const deps = (Array.isArray(first) ? first : [first]).map((d) => String(d).split("?")[0]);
      mod.acceptCallbacks.push({ deps, fn: second || (() => {}), single: typeof first === "string" });
    },
    acceptExports(_names, cb) {
      mod.acceptCallbacks.push({ deps: [id], fn: cb || (() => {}) });
    },
    dispose(cb) {
      mod.disposeCallbacks.push(cb);
    },
    prune(cb) {
      mod.pruneCallbacks.push(cb);
    },
    decline() {},
    invalidate(message) {
      // Vite's shape: the module that started the chain travels along so the
      // server can spot an invalidate that came back around and reload instead
      // of ping-ponging updates.
      const firstInvalidatedBy = currentFirstInvalidatedBy ?? id;
      const data = { path: id, message, firstInvalidatedBy };
      emit("vite:invalidate", data);
      console.warn(`[oj] ${id} invalidated${message ? ": " + message : ""}`);
      // On a Start page the frame takes Start's socket (sendCustom); with no
      // socket at all the page reloads itself, as Vite's does when disconnected.
      if (!sendCustom("vite:invalidate", data)) location.reload();
    },
    on(event, cb) {
      if (!customListeners.has(event)) customListeners.set(event, new Set());
      customListeners.get(event).add(cb);
      mod.listeners.push([event, cb]);
    },
    off(event, cb) {
      customListeners.get(event)?.delete(cb);
    },
    send(event, payload) {
      // On a Start page, through Start's socket, as `on` hears through it; on a
      // plain page before its socket opened, kept for the open (Vite awaits it).
      if (!sendCustom(event, payload) && customQueue.length < 100) {
        customQueue.push(JSON.stringify({ type: "custom", event, data: payload }));
      }
    },
  };
}

const styleTags = new Map();
const linkSheets = new Map();

// Vite's client adopts the sheets a server rendered under its attribute, so an
// update replaces them rather than adding a second copy.
if ("document" in globalThis) {
  for (const el of document.querySelectorAll("style[data-vite-dev-id]")) {
    styleTags.set(el.getAttribute("data-vite-dev-id"), el);
  }
  for (const el of document.querySelectorAll('link[rel="stylesheet"][data-vite-dev-id]')) {
    linkSheets.set(el.getAttribute("data-vite-dev-id"), el);
  }
}

export function updateStyle(id, css) {
  if (linkSheets.has(id)) return;
  let tag = styleTags.get(id);
  if (!tag) {
    tag = document.createElement("style");
    tag.setAttribute("type", "text/css");
    tag.setAttribute("data-vite-dev-id", id);
    tag.textContent = css;
    document.head.appendChild(tag);
    styleTags.set(id, tag);
  } else if (tag.textContent !== css) {
    // Rewriting identical css still replaces the sheet and its font faces.
    tag.textContent = css;
  }
}

export function removeStyle(id) {
  if (linkSheets.has(id)) {
    for (const el of document.querySelectorAll(`link[rel="stylesheet"][data-vite-dev-id="${CSS.escape(id)}"]`)) {
      el.remove();
    }
    linkSheets.delete(id);
  }
  const tag = styleTags.get(id);
  if (tag) {
    tag.remove();
    styleTags.delete(id);
  }
}

// Vite's client `injectQuery`: the query a url's dynamic import() needs,
// ahead of the url's own, for urls the dev server handles.
export function injectQuery(url, queryToInject) {
  if (url[0] !== "." && url[0] !== "/") return url;
  const pathname = url.replace(/[?#].*$/, "");
  const { search, hash } = new URL(url, "http://vite.dev");
  return `${pathname}?${queryToInject}${search ? "&" + search.slice(1) : ""}${hash || ""}`;
}

// Vite's HMRClient.currentFirstInvalidatedBy: set while an update's accept
// callbacks run, so an invalidate() they trigger names the original module.
let currentFirstInvalidatedBy;

async function prunePaths(paths) {
  for (const path of paths) {
    const mod = hotModules.get(path);
    if (!mod) continue;
    for (const dispose of mod.disposeCallbacks) await dispose(mod.data);
    for (const prune of mod.pruneCallbacks) await prune(mod.data);
  }
}

let updateChain = Promise.resolve();
function queueUpdate(update) {
  updateChain = updateChain.then(() => applyUpdate(update)).catch(() => {});
  return updateChain;
}

async function applyUpdate(update) {
  const cleanPath = update.path.split("?")[0];
  const acceptedUrl = update.acceptedPath || update.path;
  const acceptedPath = acceptedUrl.split("?")[0];
  const mod = hotModules.get(cleanPath);
  if (!mod) {
    // The module is in the server's graph but this page never loaded it (a
    // lazy route, a component behind a condition). Nothing to swap; like Vite,
    // ignore it instead of reloading a page that does not run that code.
    console.debug(`[oj] ${cleanPath} is not loaded here, ignoring update`);
    return;
  }
  const isSelf = acceptedPath === cleanPath;
  const accepts = mod.acceptCallbacks.filter((cb) => cb.deps.includes(acceptedPath));
  if (accepts.length === 0) {
    console.log(`[oj] ${cleanPath} has no accept handler for ${acceptedPath}, reloading`);
    location.reload();
    return;
  }
  // Dispose callbacks belong to the module being replaced (the accepted one).
  const disposed = hotModules.get(acceptedPath);
  const disposes = disposed ? disposed.disposeCallbacks.slice() : [];
  emit("vite:beforeUpdate", { type: "update", updates: [update] });
  try {
    for (const dispose of disposes) await dispose(disposed.data);
    const sep = acceptedUrl.includes("?") ? "&" : "?";
    let next;
    try {
      next = await import(acceptedUrl + sep + "t=" + update.timestamp);
    } catch (err) {
      if (update.isWithinCircularImport) {
        // Vite: an accepted module inside an import loop cannot recover its
        // execution order; reload the page to reset it instead of an overlay.
        console.info(
          `[oj] ${acceptedPath} failed to apply HMR as it's within a circular import. Reloading page to reset the execution order.`,
        );
        location.reload();
        return;
      }
      throw err;
    }
    try {
      currentFirstInvalidatedBy = update.firstInvalidatedBy;
      for (const cb of accepts) {
        if (isSelf || cb.single) await cb.fn(next);
        else await cb.fn(cb.deps.map((d) => (d === acceptedPath ? next : undefined)));
      }
    } finally {
      currentFirstInvalidatedBy = undefined;
    }
    clearOverlay();
    emit("vite:afterUpdate", { type: "update", updates: [update] });
    console.log(`[oj] hot updated ${update.path}`);
  } catch (err) {
    // Like Vite's warnFailedUpdate: log, but do not raise an overlay of our own.
    // A compile error behind the failed fetch already arrived as the server's
    // error frame (with the file and code frame); replacing that overlay with
    // "failed to fetch" would hide the real cause.
    emit("vite:error", { err: { message: String(err) } });
    reportHmrFailure(update.path, err);
    if (!(err instanceof Error) || !err.message.includes("fetch")) console.error(err);
    console.error(
      `[oj] Failed to reload ${update.path}. This could be due to syntax errors or importing non-existent modules. (see errors above)`,
    );
  }
}

let overlayEl = null;
let isFirstUpdate = true;

// If this is the first update and an error overlay is already showing, the page
// opened with a server compile error and the module script never finished
// loading (one of its nested imports was a 500): the boundaries above the fixed
// file were never registered, so a hot update has nothing to swap into. A full
// reload is the only way to recover, as in Vite's clearOverlayOrReloadOnFirstUpdate.
function clearOverlayOrReloadOnFirstUpdate() {
  if (isFirstUpdate && overlayEl?.isConnected) {
    location.reload();
    return "reload";
  }
  clearOverlay();
  isFirstUpdate = false;
  return "continue";
}

function showOverlay(err) {
  clearOverlay();
  if (!enableOverlay) return;
  overlayEl = new ErrorOverlay(err);
  document.body.appendChild(overlayEl);
}

function clearOverlay() {
  document.querySelectorAll(overlayId).forEach((n) => n.close());
  overlayEl = null;
}

// Links a newer one is replacing (Vite's `outdatedLinkTags`), each with that
// newer link: an update that comes before the newer one loads swaps that
// one, not the link on its way out. Each link then goes when its own
// replacement loads, and a burst of updates ends on one link, the newest.
// A replacement the page took out of the document never loads, so the link
// it was to replace is swapped again; Vite would find no link and leave the
// sheet as it is.
const outdatedLinks = new WeakMap();
// A link to the one it was put in to replace.
const replaced = new WeakMap();

function swapCss(update) {
  const links = [...document.querySelectorAll("link[rel=stylesheet]")];
  const link = links.find((l) => !outdatedLinks.get(l)?.isConnected && new URL(l.href).pathname === update.path);
  if (link) {
    const next = link.cloneNode();
    next.href = update.path + "?t=" + update.timestamp;
    // The old link goes when the new one loads or fails to, as in Vite, and
    // with it the links before it that are still there: one whose own
    // replacement was removed while it loaded hears nothing of it.
    const drop = () => {
      if (!next.isConnected) return;
      for (let old = link; old; old = replaced.get(old)) old.remove();
    };
    replaced.set(next, link);
    next.addEventListener("load", drop);
    next.addEventListener("error", drop);
    outdatedLinks.set(link, next);
    link.after(next);
    console.log(`[oj] css updated ${update.path}`);
    return;
  }
  // A stylesheet imported from JS (`import "./index.css"`) lives in a <style> tag
  // that its module wrapper wrote via updateStyle. Re-import the wrapper with a
  // fresh timestamp so it re-runs against the recompiled css and swaps the tag in
  // place, as Vite's client does for a css-update; reloading here would drop all
  // component state on every edit in a Tailwind app.
  if (styleTags.has(update.path)) {
    import(update.path + "?import&t=" + update.timestamp)
      .then(() => console.log(`[oj] css updated ${update.path}`))
      .catch((err) => {
        console.log(`[oj] css re-import failed for ${update.path}, reloading`, err);
        reportHmrFailure(update.path, err);
        location.reload();
      });
    return;
  }
  console.log(`[oj] no <link> or <style> for ${update.path}, reloading`);
  location.reload();
}

let socket = null;
let hadConnection = false;

// Liveness (socket-watchdog.js, served ahead of this file): the server pings
// every open socket each `pingMs` with Vite's {"type":"ping"}, and a socket
// silent past the deadline died without a close. Dropping it takes the path
// a close takes: this page has no record of the updates it missed, so once
// the server answers it reloads, as Vite's client does on any reconnect.
// 0: no keepalive, no watchdog.
const watchdog = ojSocketWatchdog({
  pingMs: __OJ_PING_MS__,
  socket: () => socket,
  recover: (dead) => {
    socket = null;
    lost(dead);
  },
});

// The way back after a lost socket (socket-watchdog.js): nothing while the
// page is hidden, a backoff while it is shown. Before a first connection the
// attempt is a connect; after one, a ping (see `lost`). Made after the
// watchdog, so on `online` the watchdog drops the socket of the network
// before, and the schedule's attempt comes after, not under, that drop.
const schedule = ojReconnectSchedule({ attempt: () => (hadConnection ? ping() : connect()) });

// The page's socket when it is open and still within its deadline, else
// null. The deadline is checked first, as engine.io checks its ping timeout
// before a write (a throttled timer may not have fired yet): a frame never
// goes into a socket already presumed dead.
function liveSocket() {
  watchdog.check();
  return socket && socket.readyState === WebSocket.OPEN ? socket : null;
}

// Vite 8's forwardConsole channel (src/shared/forwardConsole.ts): unhandled
// errors and the configured console levels travel to the dev server as the
// custom event `vite:forward-console`, so the server (and whatever supervises
// it) sees what only the browser console knew. Sends queue until the socket
// opens — a page-boot error predates it — and are budgeted so a render loop
// cannot flood the socket.
const forwardQueue = [];
// `hot.send` frames from before the socket opened, sent at the open.
const customQueue = [];
let forwardSpent = 0;
let forwardWindow = Date.now();
function forwardSend(data) {
  const now = Date.now();
  if (now - forwardWindow >= 60000) {
    forwardSpent = 0;
    forwardWindow = now;
  }
  if (forwardSpent >= 100) return;
  forwardSpent++;
  if (sendCustom("vite:forward-console", data)) return;
  const frame = JSON.stringify({ type: "custom", event: "vite:forward-console", data });
  if (forwardQueue.length < 50) forwardQueue.push(frame);
}

// Whether this client opened the page's socket itself: on a Start document
// it does not (Start's client holds it), unless the document is a worker's
// (`decide`), when the mark stays but the frames are this socket's.
let holdsSocket = false;

// A custom frame to the server: on this client's socket, or, on a TanStack
// Start document, where Start's client holds the page's socket, through
// that client (live-reload.js, `bus.post`). False when neither can take it.
function sendCustom(event, data) {
  const live = liveSocket();
  if (live) {
    live.send(JSON.stringify({ type: "custom", event, data }));
    return true;
  }
  if (globalThis.__ojPageClient && !holdsSocket) {
    // Start's client may not have run yet (this module evaluated through an
    // app's import first): its outbox goes out when its socket opens.
    const bus = (globalThis.__ojStartHmr ??= {});
    if (typeof bus.post === "function") bus.post({ type: "custom", event, data });
    else if ((bus.outbox ??= []).length < 100) bus.outbox.push({ type: "custom", event, data });
    return true;
  }
  return false;
}

function forwardError(type, error) {
  forwardSend({
    type,
    data: {
      name: (error && error.name) || "Unknown Error",
      message: (error && error.message) || String(error),
      stack: error && error.stack,
    },
  });
}

// JSON-shaped (as this client always printed), with Vite's prettyFormat's
// markers where JSON has none: a reference seen again as "[Circular]", a
// function as "[Function: name]", a BigInt with its "n", and nothing below a
// depth of 3 ("[Object]", "[Array]"), so a cyclic React element or a store
// prints as a line rather than as "[object Object]" or the whole graph.
function consoleSafe(value, seen, depth) {
  if (typeof value === "bigint") return value + "n";
  if (typeof value === "function") return `[Function: ${value.name || "anonymous"}]`;
  if (typeof value === "symbol") return String(value);
  if (typeof value === "undefined") return "undefined";
  if (value === null || typeof value !== "object") return value;
  if (value instanceof Error) return value.stack || String(value);
  if (seen.has(value)) return "[Circular]";
  if (depth >= 3) return Array.isArray(value) ? "[Array]" : "[Object]";
  if (typeof value.toJSON === "function") return consoleSafe(value.toJSON(), seen, depth);
  seen.add(value);
  let out;
  if (Array.isArray(value)) {
    out = value.map((item) => consoleSafe(item, seen, depth + 1));
  } else {
    out = {};
    for (const key of Object.keys(value)) {
      try {
        out[key] = consoleSafe(value[key], seen, depth + 1);
      } catch {
        out[key] = "[Throws]";
      }
    }
  }
  seen.delete(value);
  return out;
}
function stringifyConsoleArg(arg) {
  if (typeof arg === "string") return arg;
  if (typeof arg === "bigint") return arg + "n";
  if (arg instanceof Error) return arg.stack || String(arg);
  try {
    return JSON.stringify(consoleSafe(arg, new Set(), 0)) ?? String(arg);
  } catch {
    return String(arg);
  }
}

// At most `max` UTF-16 units, never cut inside a surrogate pair: a lone half
// is no JSON string the server reads, and the whole event would be lost.
function clipMessage(text, max) {
  if (text.length <= max) return text;
  let end = max;
  const code = text.charCodeAt(end - 1);
  if (code >= 0xd800 && code <= 0xdbff) end -= 1;
  return text.slice(0, end) + "…";
}

// A compact take on Vite's formatConsoleArgs: the leading format string's
// %-specifiers consume arguments, the rest are appended stringified.
function formatConsoleArgs(args) {
  if (args.length === 0) return "";
  if (typeof args[0] !== "string") return args.map(stringifyConsoleArg).join(" ");
  let i = 1;
  const message = args[0].replace(/%[sdjifoOc%]/g, (spec) => {
    if (spec === "%%") return "%";
    if (i >= args.length) return spec;
    const arg = args[i++];
    switch (spec) {
      case "%s":
        if (typeof arg === "bigint") return arg + "n";
        return typeof arg === "object" && arg != null ? stringifyConsoleArg(arg) : String(arg);
      case "%d":
        if (typeof arg === "bigint") return arg + "n";
        if (typeof arg === "symbol") return "NaN";
        return Number(arg).toString();
      case "%i":
        return typeof arg === "bigint" ? arg + "n" : String(parseInt(String(arg), 10));
      case "%f":
        return String(parseFloat(String(arg)));
      case "%j":
      case "%o":
      case "%O":
        return stringifyConsoleArg(arg);
      case "%c":
        return "";
      default:
        return spec;
    }
  });
  return [message, ...args.slice(i).map(stringifyConsoleArg)].join(" ");
}

if (forwardConsole && forwardConsole.enabled) {
  for (const level of forwardConsole.logLevels || []) {
    const original = console[level];
    if (typeof original !== "function") continue;
    console[level] = (...args) => {
      original.apply(console, args);
      // Formatting touches arbitrary app values (a Symbol under %i, a
      // throwing toString): a wrapped console must never throw where the
      // stock one did not (Vite contains the same throws in sendLog's try).
      try {
        forwardSend({ type: "log", data: { level, message: clipMessage(formatConsoleArgs(args), 4096) } });
      } catch {}
    };
  }
  if (forwardConsole.unhandledErrors && typeof window !== "undefined") {
    window.addEventListener("error", (event) => {
      try {
        forwardError("error", event.error ?? (event.message ? new Error(event.message) : event));
      } catch {}
    });
    window.addEventListener("unhandledrejection", (event) => {
      try {
        forwardError("unhandled-rejection", event.reason);
      } catch {}
    });
  }
}

// `oj dev --viewer-bridge`: a tool beside the server runs a snippet in this
// page (`POST /__oj/execute`) as an async function body, and reads what it
// returned or threw. A request is run once however many times its frame
// arrives; the answer rides the socket under the request's id.
const executeHandled = new Set();
// The most a page answers with, as JSON characters: the server caps a value
// at 1 MiB, and a frame several times that would close the socket instead.
const EXECUTE_FRAME_MAX = 4 * 1024 * 1024;
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
// What the answer can carry is JSON: a BigInt as its digits, an Error (at
// any depth) as its name, message and stack, a DOM node as its tag, a cycle
// or a reference already written as "[Circular]" (a React tree reaches every
// other node from any one: copying shared references again would double the
// output per level), else its string. The walk stops at a depth and at a
// budget of output characters ("[Truncated]"), so a snippet that returns a
// large graph answers in bounded time and size.
const EXECUTE_DEPTH_MAX = 20;
const EXECUTE_OUTPUT_MAX = 256 * 1024;
function nodeTag(node) {
  const name = String(node.nodeName || "node").toLowerCase();
  const id = node.id ? "#" + node.id : "";
  return "<" + name + id + ">";
}
function jsonSafe(value, seen, depth, budget) {
  if (typeof value === "bigint") return value.toString();
  if (value === null || typeof value !== "object") {
    return typeof value === "function" || typeof value === "symbol" ? undefined : value;
  }
  if (value instanceof Error) return { name: value.name, message: value.message, stack: value.stack };
  if (typeof Node !== "undefined" && value instanceof Node) return nodeTag(value);
  if (seen.has(value)) return "[Circular]";
  if (depth >= EXECUTE_DEPTH_MAX || budget.used > EXECUTE_OUTPUT_MAX) return "[Truncated]";
  if (typeof value.toJSON === "function") return jsonSafe(value.toJSON(), seen, depth, budget);
  seen.add(value);
  let out;
  if (Array.isArray(value)) {
    out = [];
    for (const item of value) {
      if (budget.used > EXECUTE_OUTPUT_MAX) {
        out.push("[Truncated]");
        break;
      }
      budget.used += 1;
      out.push(jsonSafe(item, seen, depth + 1, budget) ?? null);
    }
  } else {
    out = {};
    for (const key of Object.keys(value)) {
      if (budget.used > EXECUTE_OUTPUT_MAX) {
        out["[Truncated]"] = true;
        break;
      }
      budget.used += key.length + 1;
      let item;
      try {
        item = jsonSafe(value[key], seen, depth + 1, budget);
      } catch {
        // A getter that throws: its key is left out.
        continue;
      }
      if (item !== undefined) {
        if (typeof item === "string") budget.used += item.length;
        out[key] = item;
      }
    }
  }
  return out;
}
function serializeExecuteValue(value) {
  if (value === undefined) return { type: "undefined" };
  try {
    const safe = jsonSafe(value, new Set(), 0, { used: 0 });
    return safe === undefined ? String(value) : safe;
  } catch {
    try {
      return String(value);
    } catch {
      return "[Unserializable]";
    }
  }
}
async function runExecute(payload) {
  const started = performance.now();
  const requestId = payload && typeof payload.request_id === "string" ? payload.request_id : "";
  const code = payload && typeof payload.code === "string" ? payload.code : "";
  if (!requestId || !code || executeHandled.has(requestId)) return;
  // Ids are never reused: clearing at the cap only bounds the set.
  if (executeHandled.size >= 10000) executeHandled.clear();
  executeHandled.add(requestId);
  let data;
  try {
    const value = await new AsyncFunction(code)();
    data = { request_id: requestId, ok: true, value: serializeExecuteValue(value) };
  } catch (err) {
    data = {
      request_id: requestId,
      ok: false,
      error: {
        name: err && typeof err === "object" && "name" in err ? String(err.name) : undefined,
        message: err instanceof Error ? err.message : String(err),
        stack: err instanceof Error ? err.stack : undefined,
      },
    };
  }
  data.duration_ms = Math.round(performance.now() - started);
  // A value past the server's cap (512 KiB as JSON) is refused there; one the
  // socket would not carry at all is answered as a failure here, since
  // `send` does not throw on size.
  let frame;
  try {
    frame = JSON.stringify(data);
  } catch (err) {
    frame = null;
    data = {
      request_id: requestId,
      ok: false,
      error: { name: "SerializationError", message: err instanceof Error ? err.message : String(err) },
      duration_ms: data.duration_ms,
    };
  }
  if (frame && frame.length > EXECUTE_FRAME_MAX) {
    data = {
      request_id: requestId,
      ok: false,
      error: { name: "TooLarge", message: "the value is over " + EXECUTE_FRAME_MAX + " characters as JSON" },
      duration_ms: data.duration_ms,
    };
  }
  sendCustom("oj:execute-result", data);
}
// A page runs snippets; a worker running this client (it dials with
// `scope=worker`, and is not counted) has no document to ask about.
if (typeof document !== "undefined") {
  if (!customListeners.has("oj:execute")) customListeners.set("oj:execute", new Set());
  customListeners.get("oj:execute").add(runExecute);
}
// On a Start document ("start", or "pending" while it still parsed: either
// means Start's client holds the socket) the custom frames arrive on that
// socket: its client hands them here (live-reload.js, `bus.onCustom`).
if (globalThis.__ojPageClient) {
  const bus = (globalThis.__ojStartHmr ??= {});
  bus.onCustom = emit;
  for (const [event, data] of bus.customBacklog?.splice(0) ?? []) emit(event, data);
}

// Tell the server an HMR update failed to apply in this page (Vite has no
// equivalent signal): the server records it as an hmr_apply_failed diagnostic
// instead of the failure living and dying in this console.
function reportHmrFailure(path, error) {
  const live = liveSocket();
  if (live) {
    live.send(
      JSON.stringify({
        type: "custom",
        event: "oj:hmr-result",
        data: { ok: false, path, error: clipMessage(String(error), 4096) },
      }),
    );
  }
}

// The dev `base` this client is served under (Vite's __BASE__).
const base = new URL(import.meta.url).pathname.replace(/@oj\/client\.js$/, "");

// Where the socket lives (Vite's client): `server.hmr.{protocol,host,clientPort,
// path}` override the page's own origin, and the per-process token lets the
// server tell this page apart from another origin's.
function socketUrl() {
  const proto = hmrProtocol || (location.protocol === "https:" ? "wss" : "ws");
  const hostname = hmrHostname || location.hostname;
  const port = hmrPort || location.port;
  const host = port ? `${hostname}:${port}` : hostname;
  // A worker says so: it is no viewer of the page (viewer bridge).
  const scope = typeof document === "undefined" ? "&scope=worker" : "";
  return `${proto}://${host}${hmrPath}?token=${wsToken}${scope}`;
}

function connect() {
  holdsSocket = true;
  const ws = new WebSocket(socketUrl());
  socket = ws;
  watchdog.heard();
  // Events of a socket the watchdog dropped are no longer this page's.
  const current = () => socket === ws;
  ws.addEventListener("message", (event) => {
    if (!current()) return;
    watchdog.heard();
    let msg;
    try {
      msg = JSON.parse(event.data);
    } catch {
      return;
    }
    // What a Start app's pages were told on Start's own socket, said here
    // for a tool that reads this channel: nothing a page on this client
    // loaded, and its own updates come from the module graph it runs.
    if (msg.ojStart) return;
    if (msg.type === "connected") {
      // Vite-protocol greeting; nothing to do.
    } else if (msg.type === "update") {
      // Vite's UpdatePayload: css-update entries swap stylesheets, js-update
      // entries re-import boundaries.
      if (clearOverlayOrReloadOnFirstUpdate() === "reload") return;
      for (const u of msg.updates || []) {
        if (u.type === "css-update") swapCss(u);
        else queueUpdate(u);
      }
    } else if (msg.type === "css-update") {
      swapCss(msg);
    } else if (msg.type === "full-reload") {
      emit("vite:beforeFullReload", msg);
      if (msg.path && msg.path.endsWith(".html")) {
        // An edited page reloads only the tabs showing it (Vite's client);
        // index.html is the SPA shell behind every route, so it always does.
        const pagePath = decodeURI(location.pathname);
        const payloadPath = base + msg.path.slice(1);
        if (
          pagePath !== payloadPath &&
          msg.path !== "/index.html" &&
          !(pagePath.endsWith("/") && pagePath + "index.html" === payloadPath)
        ) {
          console.log(`[oj] ${msg.path} changed, not this page`);
          return;
        }
      }
      console.log("[oj] full reload:", msg.reason || msg.path || "");
      location.reload();
    } else if (msg.type === "prune") {
      emit("vite:beforePrune", msg);
      prunePaths(msg.paths || []);
    } else if (msg.type === "error") {
      // Vite's ErrorPayload carries `err`; older oj frames carried `message`.
      const err = msg.err || { message: msg.message };
      emit("vite:error", { err });
      if (enableOverlay) showOverlay(err);
      else console.error(`[oj] Internal Server Error\n${err.message}\n${err.stack || ""}`);
    } else if (msg.type === "custom") {
      emit(msg.event, msg.data);
    }
  });
  ws.addEventListener("open", () => {
    if (!current()) return;
    watchdog.heard();
    schedule.opened();
    hadConnection = true;
    emit("vite:ws:connect", { webSocket: ws });
    for (const frame of forwardQueue.splice(0)) ws.send(frame);
    for (const frame of customQueue.splice(0)) ws.send(frame);
    console.log("[oj] dev server connected");
  });
  ws.addEventListener("close", () => {
    if (current()) lost(ws);
  });
}

// The page's socket closed, or the watchdog dropped it.
function lost(ws) {
  emit("vite:ws:disconnect", { webSocket: ws });
  if (hadConnection) {
    // The server went away (a config or .env change restarts it): its module
    // graph, defines, caches and socket token are new, so the page's modules
    // are stale. Like Vite's client, ping at once (a restart that is already
    // back reloads the page now), then on the schedule until it answers, and
    // reload (the fresh page loads a client carrying the new token).
    console.log("[oj] dev server connection lost, polling for restart...");
    ping();
    return;
  }
  console.log("[oj] dev server disconnected, reconnecting");
  schedule.lost();
}

// On a TanStack Start document (Start dev's `/@vite/client`) Start's client
// holds the socket: these exports load, but no update reaches them.
// "pending": the document was still parsing, so its tag may yet come.
if (globalThis.__ojPageClient === "pending") {
  const decide = () => {
    if (!document.querySelector('script[src*="/@oj-start/live-reload.js"]:not([data-oj-hmr="page"])')) {
      // This client holds the socket after all: its frames go on it, never
      // through Start's bus, and Start's client hands it no frames (the mark
      // stays: it says the client ran while the document parsed).
      holdsSocket = true;
      const bus = (globalThis.__ojStartHmr ??= {});
      bus.onCustom = () => {};
      bus.customBacklog = [];
      connect();
    }
  };
  // The mark outlives the parse it was made in: a copy of this client that
  // evaluates after it has no DOMContentLoaded left to wait for.
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", decide, { once: true });
  else decide();
} else if (!globalThis.__ojPageClient) {
  connect();
}

// One ping of Vite 5's waitForSuccessfulPing (today's pings with a
// `vite-ping` socket): any HTTP answer from the socket's host means the
// server is back (the ws route itself replies to a plain GET), and the page
// reloads; none, and the schedule sets the next.
async function ping() {
  const url = socketUrl().replace(/^ws/, "http").split("?")[0];
  try {
    await fetch(url, { mode: "no-cors", headers: { Accept: "text/x-vite-ping" } });
  } catch {
    schedule.lost();
    return;
  }
  console.log("[oj] dev server restarted, reloading");
  location.reload();
}
