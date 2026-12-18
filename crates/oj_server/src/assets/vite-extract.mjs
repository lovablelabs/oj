// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

import { createRequire, isBuiltin, syncBuiltinESMExports } from "node:module";
import { pathToFileURL, fileURLToPath } from "node:url";
import { dirname, isAbsolute, resolve, sep } from "node:path";
import fs, { writeFileSync, readFileSync, existsSync, unlinkSync } from "node:fs";
import { format } from "node:util";
import {
  asNode,
  esmEntry,
  pluginContextMeta,
  recordStartImportProtection,
  startRouterGenerator,
} from "./vite-config-node.mjs";
import {
  LOVABLE_TAGGER_PLUGIN,
  OJ_NATIVE_PLUGIN_NAMES,
  OJ_UNSUPPORTED_PLUGIN_NAMES,
  flattenPlugins,
  isReimplemented,
  isSourceTagsPlugin,
  nativeByName,
  settled,
  sourceTagsHandler,
  transformedCode,
} from "./native-plugins.mjs";

// The slice of Vite's mergeConfigRecursively these assets need (twin copies:
// one in vite-extract.mjs, one in plugin-host.mjs — keep them byte-identical):
// null and undefined override values are skipped (a `key: null` override must
// not clobber a set value), arrays concatenate, PLAIN objects (Vite's
// isObject: `Object.prototype.toString === "[object Object]"`) merge
// recursively — a class instance or RegExp is a value, so a later one
// replaces the earlier instead of being spread into a bare `{}` — scalars and
// functions take the later value, and a `true` on either side of ssr/resolve
// `noExternal`/`external` wins over lists (mergeConfigRecursively's special
// case).
const environmentPathRE = /^environments\.[^.]+$/;
const isPlainObject = (value) => Object.prototype.toString.call(value) === "[object Object]";
function mergeConfigLite(defaults, overrides, rootPath = "") {
  const merged = { ...defaults };
  for (const key of Object.keys(overrides ?? {})) {
    const value = overrides[key];
    if (value == null) continue;
    const existing = merged[key];
    if (
      (key === "noExternal" || key === "external") &&
      (rootPath === "ssr" || rootPath === "resolve") &&
      (existing === true || value === true)
    ) {
      merged[key] = true;
      continue;
    }
    if (existing == null) merged[key] = value;
    else if (Array.isArray(existing) || Array.isArray(value)) {
      merged[key] = [...(Array.isArray(existing) ? existing : [existing]), ...(Array.isArray(value) ? value : [value])];
    } else if (isPlainObject(existing) && isPlainObject(value)) {
      // As in Vite: an `environments.<name>` node restarts path tracking, so
      // `environments.ssr.resolve.noExternal` merges like `resolve.noExternal`.
      merged[key] = mergeConfigLite(
        existing,
        value,
        rootPath && !environmentPathRE.test(rootPath) ? `${rootPath}.${key}` : key,
      );
    } else merged[key] = value;
  }
  return merged;
}

// Extraction inputs, assigned by `extract()` below. The extraction engine is
// short-lived (one isolate per extraction), so per-run state lives safely at
// module scope; a direct import for unit tests runs no side effects.
let configPath;
let appRoot;
let command;
let mode;
// false when the mode is only the command's default, not a CLI `--mode`, so a
// `mode` named by the config file may win (Vite: inlineConfig.mode || config.mode).
let modeExplicit;
// oj's cache dir for this app, excluded from the read recorder below.
let ojCacheDir = null;

// Everything extraction (Vite's own notices, oj's "not applied" warnings, the
// config's plugin prints) would have written to stderr. The result is a
// RETURNED value now, so a config that prints garbage can no longer corrupt
// the result channel; the transcript travels back as `__stderr` for the Rust
// side to print and replay on cache hits. Outside `extract()` (a direct unit
// test import) the sink is the real stderr.
let emitStderr = (text) => process.stderr.write(text);

// A run on the plugin host's own engine (oj starts it alongside the
// extraction): the host takes it over (`globalThis.__ojConfigRun`) instead of
// evaluating the config and running its hooks a second time, as Vite's one
// resolveConfig serves its whole server.
let keepForHost = false;
// The command line's inline config (`--port`, `--host`) the resolve runs
// under, as Vite's CLI passes it: the config hooks see it.
let cliInline = null;
// Vite's isSsrBuild (config.ts, computed from the inline config before the
// file loads): a build whose command line names `--ssr`.
const inlineSsrBuild = () => command === "build" && !!(cliInline && cliInline.build && cliInline.build.ssr);
// The kept run, published once the values are emitted.
let keptRun = null;
// Whether an extraction is running: the process wrappers below (stdio,
// console, fs, process.env) capture and record only then, and pass through
// after. They stay installed: a module the config loaded may hold one (a
// package's `const log = console.error`), and on the host's engine that
// module serves the host for its whole life, so what it holds must work.
let capturing = false;

let captureSink = null;
let outputWrapped = false;
function installOutputCapture(chunks) {
  const capture = (text) => {
    chunks.push(text);
  };
  captureSink = capture;
  emitStderr = (text) => (capturing && captureSink ? captureSink(text) : process.stderr.write(text));
  if (outputWrapped) return;
  outputWrapped = true;
  const asText = (chunk) => (typeof chunk === "string" ? chunk : new TextDecoder().decode(chunk));
  const wrapWrite = (stream, sink) => {
    try {
      const write = stream.write;
      const wrapper = function (chunk, ...rest) {
        // Past the extraction, whatever the stream writes with now (the
        // host's own, when it replaced this one).
        if (!capturing) return (stream.write !== wrapper ? stream.write : write).call(this, chunk, ...rest);
        sink(asText(chunk));
        const cb = rest.find((a) => typeof a === "function");
        if (cb) cb();
        return true;
      };
      stream.write = wrapper;
    } catch {}
  };
  // stderr joins the transcript; stdout is swallowed, as the old subprocess's
  // captured-then-dropped stdout was. Deno's console writes past process.std*
  // straight to the fds, so the console methods are wrapped too.
  wrapWrite(process.stderr, (text) => captureSink?.(text));
  wrapWrite(process.stdout, () => {});
  try {
    const fmt = (args) => {
      try {
        return format(...args);
      } catch {
        return args.map(String).join(" ");
      }
    };
    for (const name of ["error", "warn", "log", "info", "debug", "trace"]) {
      const original = console[name];
      const captured = name === "error" || name === "warn";
      const wrapper = function (...args) {
        // Past the extraction, whatever the console does now (the host's
        // own routing, when it replaced this one).
        if (!capturing) return (console[name] !== wrapper ? console[name] : original).apply(this, args);
        if (captured) captureSink?.(fmt(args) + "\n");
      };
      console[name] = wrapper;
    }
  } catch {}
}

// Extraction used to run in its own node child whose env writes and cwd died
// with it. In-process, shadow `process.env` with a plain copy (config code
// sees, and mutates, a private environment seeded from the real one — Vite's
// NODE_ENV dance and loadEnv writes never leak into oj or a parallel
// extraction) and pin `process.cwd()` to the app root, where the old child
// ran. fs calls on relative paths still resolve against oj's real cwd.
// The env as the process started, for `__envDelta`: what the config and
// its plugins' config() hooks wrote (a value computed at config time, such
// as a git sha read into a VITE_ var), which Vite's import.meta.env carries.
// Only the `envPrefix` names go out: the output is cached on disk, and a
// config that loads a .env file into process.env writes its secrets there.
const envAtStart = { ...process.env };
function envDelta(prefixes) {
  const delta = {};
  for (const [k, v] of Object.entries(process.env)) {
    if (typeof v !== "string" || envAtStart[k] === v) continue;
    if (prefixes.some((p) => k.startsWith(p))) delta[k] = v;
  }
  return delta;
}
function isolateProcessForExtraction() {
  try {
    Object.defineProperty(process, "env", {
      value: recordingEnv({ ...process.env }),
      configurable: true,
      writable: true,
    });
  } catch {}
  try {
    process.cwd = () => appRoot;
  } catch {}
  recordChildEnvInheritance();
}

// A child the config spawns without an `env` of its own inherits the real
// environment, which the engine's child_process takes from Deno.env.toObject()
// and not from the shadow above: a read of every var, as the config listing
// the env is. A spawn that names its env reads the shadow to build it. A read
// through Deno.env.get, or a worker thread's own process.env, is still unseen.
let childEnvHooked = false;
function recordChildEnvInheritance() {
  if (childEnvHooked) return;
  const env = globalThis.Deno?.env;
  if (!env || typeof env.toObject !== "function") return;
  const toObject = env.toObject;
  try {
    env.toObject = function (...args) {
      if (capturing && !observedEnvEnumerated && readByConfigCode()) observedEnvEnumerated = true;
      return toObject.apply(this, args);
    };
    childEnvHooked = true;
  } catch {}
}

// The env vars the config evaluation read. Vite evaluates the config on
// every start, so a config that reads `process.env.API_URL` (directly, in a
// plugin, or through `loadEnv(mode, dir, "")`) gets that start's value; the
// Rust extraction cache stamps each value read (`__envReads`), and the whole
// env when the config listed it (`__envEnumerated`). Reads from Vite's own
// toolchain and from oj's scripts alone are left out: Vite's loadEnv copies
// the whole env on every resolve, and what it keeps is the `envPrefix` vars
// (`__envPrefixes`), stamped by prefix. A read counts when any frame of its
// stack belongs to other code (the config, a plugin), so `loadEnv` called by
// the config counts and `loadEnv` called by resolveConfig does not.
const observedEnvReads = new Set();
// The vars whose presence alone the evaluation asked (`"X" in process.env`).
const observedEnvProbed = new Set();
// The evaluation listed the env's names (`Object.keys(process.env)`): a name
// coming or going is a change, a value is not until something reads it.
let observedEnvListed = false;
// The evaluation took every value (a child inherited the env). A copy of
// the env (`{ ...process.env }`, `Object.entries`, `Object.assign`, a for-in
// reading each key, Vite's own `loadEnv` called from the config, which
// spreads it) is the same thing read another way: a listing by config code,
// then a sweep that reads every name it listed (observedEnvCopied). Either
// way the key is the whole env, less the session bookkeeping
// (oj_env::session), so the shell's `PWD` and `_` leave the key. A sweep's
// reads are not reads by name: V8 asks each key's descriptor and then its
// value, in listing order, so the value read right after a key's in-order
// descriptor is the walk's (sweptKeys), and `__envReads` keeps only what
// code read by name, before, after or beside the copy (`process.env.PWD`
// next to `loadEnv`), which the digest keys on whether the env was copied or
// not. A walk that reads some keys and skips others (`for (k in env) if
// (k.startsWith("APP_")) ...`) is no copy: its reads are reads by name, and
// go out in `__envReads`. A walk whose reads all come after the listing
// (`Object.keys(env).map((k) => env[k])`, `JSON.stringify(env)`) is reads by
// name that add up to a copy: enumerated, with `PWD` and `_` keyed too (a
// miss per directory, never a stale hit). A write inside a for-in body
// breaks the walk's order and turns the rest into reads by name likewise.
// A walk's reads belong to its listing: when the next listing starts, or at
// the end, a listing that did not become a copy hands its reads over to
// the reads by name, so a `for (k in env) if (k === "PWD")` before a
// `loadEnv` still keys `PWD`. A read counts as the walk's only while the
// walk has been a pure sweep so far (every key read right after its
// descriptor): after `Object.keys`, or past the first key a filtering
// for-in skipped, a read is by name, the one of the listing's last key too.
let observedEnvEnumerated = false;
// Config code listed the env and then, in a sweep or by name, read every
// name it listed: a copy. Set once, kept: a later listing that sees a key
// the toolchain wrote since does not unmake it. `listingCopied` is the same
// for the current listing alone.
let observedEnvCopied = false;
let listingCopied = false;
// The names the last listing by config code returned, and whether the last
// listing (by anyone) was config code's: a toolchain sweep is not a copy.
let listingByConfig = null;
let listingIsConfigs = false;
// The keys the current config-code listing's walk read so far, the key whose
// in-order descriptor was just asked (its value read next is the walk's),
// and whether the walk has read every key right after its descriptor so far.
const sweptKeys = new Set();
let sweepKey = null;
let walkSweeping = true;
// The keys the last listing returned: V8 asks the descriptor of each, in this
// order, for its enumerable bit (Object.keys, for-in, a spread), which is the
// listing's own step, not a read of the value; a descriptor asked out of that
// order is code reading it.
let listedKeys = null;
let listedAt = 0;
const OJ_SCRIPT_DIR = (() => {
  try {
    return dirname(fileURLToPath(import.meta.url));
  } catch {
    return null;
  }
})();
const TOOLCHAIN_FILE =
  /[\\/]node_modules[\\/](?:vite|rolldown|esbuild|@rolldown[\\/][^\\/]+|@esbuild[\\/][^\\/]+)[\\/]/;
// The engine's shim that imports a CommonJS module: written in the app root,
// on the stack of every module-scope read a required dependency makes.
const REQUIRE_SHIM = /[\\/]__oj_node_require_esm__\.mjs$/;
// The bundles the no-vite fallback writes beside this script (loadConfig):
// the config's own code, in oj's directory.
const configBundles = new Set();

/** The file of every frame on the caller's stack, or null when V8 will not say. */
function stackFiles() {
  const prepare = Error.prepareStackTrace;
  const limit = Error.stackTraceLimit;
  try {
    Error.stackTraceLimit = 64;
    Error.prepareStackTrace = (_, sites) => sites.map((site) => site.getFileName?.() ?? "");
    const files = new Error().stack;
    return Array.isArray(files) ? files : null;
  } catch {
    return null;
  } finally {
    Error.prepareStackTrace = prepare;
    Error.stackTraceLimit = limit;
  }
}

/** Whether code other than Vite's toolchain and oj's scripts asked. */
function readByConfigCode() {
  const files = stackFiles();
  // Unknown: count it. A read too many costs a cache miss, one too few a stale config.
  if (!files) return true;
  return files.some((file) => {
    if (!file || /^(?:node|ext|internal|deno):/.test(file)) return false;
    let path = file;
    if (path.startsWith("file:")) {
      try {
        path = fileURLToPath(path);
      } catch {}
    }
    if (configBundles.has(path)) return true;
    if (OJ_SCRIPT_DIR && dirname(path) === OJ_SCRIPT_DIR) return false;
    return !TOOLCHAIN_FILE.test(path) && !REQUIRE_SHIM.test(path);
  });
}

/** A listing that did not become a copy hands its walk's reads to the reads by name. */
function closeListing() {
  if (!listingCopied) for (const k of sweptKeys) observedEnvReads.add(k);
  sweptKeys.clear();
  listingCopied = false;
  walkSweeping = true;
}

function recordingEnv(env) {
  // Whether the last listing by config code is read through by now.
  const noteCopy = () => {
    if (listingCopied || listingByConfig === null) return;
    if (sweptKeys.size + observedEnvReads.size < listingByConfig.length) return;
    if (listingByConfig.every((k) => sweptKeys.has(k) || observedEnvReads.has(k))) {
      listingCopied = true;
      observedEnvCopied = true;
    }
  };
  const note = (key) => {
    if (!capturing || typeof key !== "string" || observedEnvReads.has(key)) return;
    if (readByConfigCode()) {
      observedEnvReads.add(key);
      noteCopy();
    }
  };
  const probe = (key) => {
    if (!capturing || typeof key !== "string" || observedEnvReads.has(key) || observedEnvProbed.has(key)) return;
    if (readByConfigCode()) observedEnvProbed.add(key);
  };
  return new Proxy(env, {
    get(target, key, receiver) {
      if (sweepKey !== null && sweepKey === key && listingIsConfigs && walkSweeping) {
        // The walk's own read of the key whose descriptor it just asked. (A
        // toolchain walk's goes to `note`, which asks whose frame it is.)
        if (capturing && typeof key === "string") {
          sweptKeys.add(key);
          noteCopy();
        }
      } else {
        note(key);
      }
      sweepKey = null;
      return Reflect.get(target, key, receiver);
    },
    has(target, key) {
      sweepKey = null;
      probe(key);
      return Reflect.has(target, key);
    },
    getOwnPropertyDescriptor(target, key) {
      if (listedKeys && listedKeys[listedAt] === key) {
        if (++listedAt === listedKeys.length) listedKeys = null;
        // The key before went unread: the walk is no sweep.
        if (sweepKey !== null) walkSweeping = false;
        sweepKey = key;
      } else {
        listedKeys = null;
        sweepKey = null;
        note(key);
      }
      return Reflect.getOwnPropertyDescriptor(target, key);
    },
    ownKeys(target) {
      const keys = Reflect.ownKeys(target);
      closeListing();
      listedKeys = keys.length ? keys : null;
      listedAt = 0;
      sweepKey = null;
      listingIsConfigs = capturing && readByConfigCode();
      if (listingIsConfigs) {
        observedEnvListed = true;
        listingByConfig = keys.filter((k) => typeof k === "string");
        noteCopy();
      }
      return keys;
    },
  });
}

// Vite's defaultNodeEnv follows the COMMAND, never the mode (node.js
// resolveConfig: serve resolves with defaultNodeEnv "development", build with
// "production"), so `build --mode staging` still sees NODE_ENV=production and
// isProduction=true. Pre-set before any plugin or config code evaluates, as
// resolveConfig sets it before loadConfigFromFile (`if (!isNodeEnvSet)
// process.env.NODE_ENV = defaultNodeEnv`). The untouched pre-set is UNSET
// again right before a real vite.resolveConfig run (unsetOjNodeEnvForResolve):
// it must not make Vite compute isNodeEnvSet=true — its VITE_USER_NODE_ENV
// handling stays live — while a config module that ASSIGNED
// process.env.NODE_ENV at module scope keeps its value through resolveConfig
// (Vite snapshots isNodeEnvSet before the load); resolveConfig then re-sets
// the identical default itself from the defaultNodeEnv oj passes. (The twin
// logic in plugin-host.mjs still runs at module scope in its own node
// process; here it runs against the isolated process.env above.)
let defaultNodeEnv;
let nodeEnvWasSet;
const unsetOjNodeEnvForResolve = () => {
  if (!nodeEnvWasSet && process.env.NODE_ENV === defaultNodeEnv) delete process.env.NODE_ENV;
};

// Config-shaped files the config evaluation touched. The Cloudflare plugin's
// `config` hook reads the Worker config (wrangler.unstable_readConfig) from
// wherever `cloudflare({ configPath })` and `auxiliaryWorkers[].configPath`
// point — under ANY filename (a custom worker.jsonc, a
// CLOUDFLARE_VITE_WRANGLER_CONFIG_PATH override, a
// .wrangler/deploy/config.json redirect) — files the root-level cache epoch
// (wrangler.* in the app root) cannot see. Env files count too: Vite's
// resolveConfig loads `.env`, `.env.local`, `.env.${mode}` and
// `.env.${mode}.local` under the RESOLVED envDir (getEnvFilesForMode →
// loadEnv), and their values change the verdict — a mode- or
// envDir-addressed file the root-level epoch cannot name either. Recording
// the actual reads is the honest signal (no config-shape or filename
// heuristics): every read of a .json/.jsonc/.toml or .env* file observed
// during the evaluation, outside node_modules and oj's own cache dir, joins
// `__deps`, so the Rust extraction cache stamps it like a config import.
// Attempted reads and existence probes of MISSING files are recorded too —
// the absent state is stamped, so creating the file later is a cache miss.
// Growth is guarded: reads during config evaluation are few, the set dedups,
// and recording stops at a cap — flagging the overflow (`__depsTruncated`)
// so the Rust side serves the result WITHOUT caching it, an incomplete stamp
// being worse than no cache entry.
const observedConfigReads = new Set();
let observedReadsTruncated = false;
const OBSERVED_READS_MAX = 512;
let recorderInstalled = false;
function installConfigReadRecorder() {
  if (recorderInstalled) return;
  recorderInstalled = true;
  const CONFIG_FILE = /\.(?:json|jsonc|toml)$/i;
  const ENV_FILE = /(?:^|[\\/])\.env(?:\.[^\\/]*)?$/;
  const record = (p) => {
    if (!capturing) return;
    try {
      const s = typeof p === "string" ? p : p instanceof URL ? fileURLToPath(p) : null;
      if (!s || !(CONFIG_FILE.test(s) || ENV_FILE.test(s))) return;
      // Exclusions run on the RESOLVED path: resolve() also normalizes the
      // separators, so a forward-slash path on win32 cannot dodge the
      // node_modules check.
      const abs = resolve(appRoot, s);
      if (abs.split(sep).includes("node_modules") || abs.split(sep).includes(".oj-cache")) return;
      if (ojCacheDir && (abs === ojCacheDir || abs.startsWith(ojCacheDir + sep))) return;
      if (observedConfigReads.size >= OBSERVED_READS_MAX) {
        // Only a genuinely NEW path past the cap makes the stamp incomplete.
        if (!observedConfigReads.has(abs)) observedReadsTruncated = true;
        return;
      }
      observedConfigReads.add(abs);
    } catch {}
  };
  const wrap = (obj, name) => {
    const orig = obj[name];
    if (typeof orig !== "function") return;
    obj[name] = function (p, ...rest) {
      record(p);
      return orig.call(this, p, ...rest);
    };
  };
  // The core fs singleton: patched before any plugin code loads, so CJS
  // require("fs") consumers (wrangler) and ESM default-import consumers see
  // the wrappers. Under the embedded engine syncBuiltinESMExports is a no-op
  // (Deno's node:fs named bindings are the polyfill's own, not the default
  // object's properties), so `import { readFileSync } from "node:fs"`
  // consumers are NOT observed here — recordEnvFilesForMode below stamps the
  // env files Vite loads that way deterministically instead.
  for (const name of ["readFileSync", "readFile", "existsSync", "statSync"]) wrap(fs, name);
  wrap(fs.promises, "readFile");
  wrap(fs.promises, "stat");
  syncBuiltinESMExports();
}

// The env files Vite's resolveConfig loads for the resolved mode and envDir
// (getEnvFilesForMode -> loadEnv), stamped whether present or absent: their
// values change the extracted verdict, and Vite reads them through named fs
// imports the recorder cannot observe under the embedded engine. A fixed set
// of four known paths, so they join the stamp directly, outside the
// recorder's overflow accounting.
function recordEnvFilesForMode(resolvedMode, envDir) {
  // `envDir: false`: Vite reads no env file, so none is a dependency.
  if (envDir === false) return;
  const dir = resolve(appRoot, envDir || ".");
  for (const name of [".env", ".env.local", `.env.${resolvedMode}`, `.env.${resolvedMode}.local`]) {
    observedConfigReads.add(resolve(dir, name));
  }
}

let appRequire;
let directDeps = [];
function resolvePkg(spec) {
  try {
    return appRequire.resolve(spec);
  } catch {}
  for (const anchor of directDeps) {
    let dir;
    try {
      dir = dirname(appRequire.resolve(anchor + "/package.json"));
    } catch {
      continue;
    }
    try {
      return appRequire.resolve(spec, { paths: [dir] });
    } catch {}
  }
  return null;
}

// TanStack Start puts the route tree and reads the routes where
// tanstackStart({ srcDirectory, router }) says (src/routeTree.gen.ts and
// src/routes by default): start-plugin-core's parseStartConfig resolves both
// and passes them to the router generator inline, over tsr.config.json. The
// generator its router plugin runs from configResolved has them, so the run
// the app's resolveConfig makes is recorded here.
let startRouterPaths = null;

// Wraps the router generator Start's router plugin imports (resolved the way
// Start's own packages resolve it, so it is the same module instance) to
// record the first run's paths and options. Returns the undo.
async function recordStartRouterPaths() {
  startRouterPaths = null;
  const generator = await startRouterGenerator(appRoot);
  const proto = generator?.prototype;
  const run = proto?.run;
  if (typeof run !== "function") return () => {};
  proto.run = function (...args) {
    const c = this?.config;
    if (!startRouterPaths && typeof c?.routesDirectory === "string" && typeof c?.generatedRouteTree === "string") {
      startRouterPaths = {
        routesDirectory: c.routesDirectory,
        generatedRouteTree: c.generatedRouteTree,
        options: startRouterOptions(c),
      };
      // The generator read tsr.config.json (present or absent) through named
      // fs imports the recorder cannot observe; its options are in `options`.
      observedConfigReads.add(resolve(this.root ?? appRoot, "tsr.config.json"));
    }
    return run.apply(this, args);
  };
  return () => {
    proto.run = run;
  };
}

// The router generator's options that are data (config.js `configSchema`),
// as Start's generator resolved them: the route tree generation passes them
// inline, as Start does. oj owns `target`, `plugins` and `autoCodeSplitting`.
// `codeSplittingOptions` is the code splitter's (router-plugin's config.ts),
// on the same config: its `defaultBehavior` is data for oj's splitter; a
// `splitBehavior` function, which drops out of the JSON form, is recorded
// as the word "function", so the Rust side can say it is not honored.
const START_ROUTER_OPTIONS = [
  "virtualRouteConfig",
  "routeFilePrefix",
  "routeFileIgnorePrefix",
  "routeFileIgnorePattern",
  "quoteStyle",
  "semicolons",
  "routeTreeFileHeader",
  "indexToken",
  "routeToken",
  "pathParamsAllowedCharacters",
  "disableTypes",
  "addExtensions",
  "enableRouteTreeFormatting",
  "customScaffolding",
  "tmpDir",
  "importRoutesUsingAbsolutePaths",
  "codeSplittingOptions",
];

function startRouterOptions(c) {
  const options = {};
  for (const k of START_ROUTER_OPTIONS) {
    const v = c[k];
    // A token RegExp in the schema's JSON form, which createTokenRegex reads alike.
    if (v instanceof RegExp) options[k] = { regex: v.source, flags: v.flags };
    else if (v !== undefined) {
      // Recorded as the data it is; a value that is none (the schema allows
      // none) is left out, never a throw inside Start's own generator run.
      try {
        const data = JSON.parse(JSON.stringify(v));
        if (data !== undefined) options[k] = data;
      } catch {}
    }
  }
  if (typeof c.codeSplittingOptions?.splitBehavior === "function") {
    options.codeSplittingOptions = { ...(options.codeSplittingOptions ?? {}), splitBehavior: "function" };
  }
  // Start's footer (route-tree-footer.js) is its declare-module block, then
  // the app's own `routeTreeFileFooter`: the app's part is kept.
  try {
    const footer = typeof c.routeTreeFileFooter === "function" ? c.routeTreeFileFooter() : c.routeTreeFileFooter;
    if (Array.isArray(footer)) {
      // A footer whose block cannot be told apart keeps none of it: oj writes the block.
      const block = footer.findIndex((l) => /^declare module /m.test(l));
      if (block >= 0) options.routeTreeFileFooter = footer.slice(block + 1).filter((l) => typeof l === "string");
    }
  } catch {}
  return options;
}

const absDeps = (deps) => (deps ?? []).filter((d) => typeof d === "string").map((d) => resolve(appRoot, d));

// Vite's `externalize-deps` config-bundling plugin, mirrored (one copy lives
// in vite-extract.mjs, its twin in plugin-host.mjs; both assets are
// deliberately self-contained -- keep the two copies byte-identical).
// `packages: "external"` kept bare specifiers bare, so the bundle -- imported
// from the cache dir -- re-resolved them from there at import time. A config
// that relatively imports a sibling workspace package's source (a monorepo
// shape) inlines that source, whose bare deps live under the sibling's own
// node_modules, unreachable from the cache dir. Resolve every bare import from
// its importer at bundle time and externalize the resolved absolute path as a
// file:// URL instead (the output is always ESM, so an external require()
// would only reach esbuild's throwing __require shim). First-party
// resolutions -- TS/TSX sources, which Node cannot import, and anything
// outside node_modules, e.g. a tsconfig-paths alias -- are bundled like
// relative imports, as is .json (an externalized ESM .json import would need
// an import attribute).
function externalizeDepsPlugin() {
  const resolving = Symbol("oj-externalize-deps");
  const warned = new Set();
  return {
    name: "externalize-deps",
    setup(build) {
      build.onResolve({ filter: /^[^./#]/ }, async (args) => {
        // Re-entrant call from build.resolve below: let esbuild resolve it.
        if (args.pluginData === resolving) return null;
        const { path: id, importer, kind } = args;
        if (!importer || isAbsolute(id)) return null;
        if (id.startsWith("node:") || id.startsWith("bun:") || isBuiltin(id)) {
          return { path: id, external: true };
        }
        // npm: specifiers stay bare-external (Vite keeps them bare too); any
        // other scheme-shaped id (data:, ...) is esbuild's to handle natively
        // -- pathToFileURL on those would produce garbage.
        if (id.startsWith("npm:")) return { path: id, external: true };
        if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(id)) return null;
        let resolved = null;
        try {
          resolved = await build.resolve(id, {
            importer,
            resolveDir: dirname(importer),
            kind,
            pluginData: resolving,
          });
        } catch {}
        if (!resolved || resolved.errors.length > 0 || !resolved.path) {
          // Unresolvable here; keep the bare id external (the old behavior) --
          // it may still resolve at import time, and failing the bundle would
          // regress configs that load today. Say so once per id: if it does
          // fail at import time, that error names a deleted tmp bundle, not
          // the file that wrote the import.
          if (!warned.has(id)) {
            warned.add(id);
            const detail = resolved?.errors?.[0]?.text ? ` (${resolved.errors[0].text})` : "";
            process.stderr.write(
              `oj: vite.config: could not resolve "${id}" imported from ${importer}${detail}; kept as a bare import that must resolve when the bundled config loads\n`,
            );
          }
          return { path: id, external: true };
        }
        if (resolved.external) return { path: resolved.path, external: true };
        // Another resolver's non-file namespace is not ours to externalize.
        if (resolved.namespace && resolved.namespace !== "file") return null;
        if (
          /\.(?:ts|tsx|mts|cts)$/.test(resolved.path) ||
          !/[\\/]node_modules[\\/]/.test(resolved.path) ||
          resolved.path.endsWith(".json")
        ) {
          return { path: resolved.path };
        }
        return { path: pathToFileURL(resolved.path).href, external: true };
      });
    },
  };
}

// Vite's `inject-file-scope-variables` config-bundling plugin, mirrored (same
// two byte-identical copies as externalizeDepsPlugin above). The build defines
// `__dirname` / `__filename` / `import.meta.url` (and `import.meta.dirname` /
// `.filename`) as `__vite_injected_original_*` identifiers, and this onLoad
// prepends per-file consts carrying THAT file's real location, so a bundle
// imported from the cache dir still sees the original paths -- for every
// inlined file, not just the config entry. esbuild scopes and renames the
// consts per module, so each file keeps its own values.
const CONFIG_BUNDLE_DEFINES = {
  __dirname: "__vite_injected_original_dirname",
  __filename: "__vite_injected_original_filename",
  "import.meta.url": "__vite_injected_original_import_meta_url",
  "import.meta.dirname": "__vite_injected_original_dirname",
  "import.meta.filename": "__vite_injected_original_filename",
};
function injectFileScopeVariablesPlugin() {
  return {
    name: "inject-file-scope-variables",
    setup(build) {
      build.onLoad({ filter: /\.[cm]?[jt]sx?$/, namespace: "file" }, (args) => {
        const contents = readFileSync(args.path, "utf8");
        const inject =
          `const __vite_injected_original_dirname = ${JSON.stringify(dirname(args.path))};` +
          `const __vite_injected_original_filename = ${JSON.stringify(args.path)};` +
          `const __vite_injected_original_import_meta_url = ${JSON.stringify(pathToFileURL(args.path).href)};`;
        let code;
        if (contents.startsWith("#!")) {
          const nl = contents.indexOf("\n");
          code = nl === -1 ? contents + "\n" + inject : contents.slice(0, nl + 1) + inject + contents.slice(nl + 1);
        } else {
          code = inject + contents;
        }
        const loader = args.path.endsWith(".tsx")
          ? "tsx"
          : /\.(?:ts|mts|cts)$/.test(args.path)
            ? "ts"
            : args.path.endsWith(".jsx")
              ? "jsx"
              : "js";
        return { contents: code, loader };
      });
    },
  };
}

// Rolldown twins of the two esbuild config-bundling plugins above (the same
// two byte-identical copies again): an app whose vite is rolldown-vite ships
// rolldown, not esbuild, so the direct config bundle must speak both APIs.
// Semantics mirror the esbuild pair exactly -- resolve every bare import from
// its importer, keep builtins/npm: bare-external, externalize resolved
// node_modules deps as file:// URLs, and bundle TS sources, first-party files
// and .json inline -- in the hook shapes rolldown-vite's own bundleConfigFile
// installs (a filtered `resolveId` and a filtered `transform`).
function externalizeDepsRolldownPlugin() {
  const warned = new Set();
  return {
    name: "externalize-deps",
    resolveId: {
      filter: { id: /^[^./#]/ },
      async handler(id, importer) {
        if (!importer || isAbsolute(id)) return null;
        if (id.startsWith("node:") || id.startsWith("bun:") || isBuiltin(id)) {
          return { id, external: true };
        }
        // npm: specifiers stay bare-external (Vite keeps them bare too); any
        // other scheme-shaped id (data:, ...) is the bundler's to handle
        // natively -- pathToFileURL on those would produce garbage.
        if (id.startsWith("npm:")) return { id, external: true };
        if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(id)) return null;
        let resolved = null;
        try {
          // skipSelf defaults on: this.resolve never re-enters this hook.
          resolved = await this.resolve(id, importer);
        } catch {}
        if (!resolved || !resolved.id) {
          // Unresolvable here; keep the bare id external (see the esbuild
          // twin: it may still resolve at import time), saying so once.
          if (!warned.has(id)) {
            warned.add(id);
            process.stderr.write(
              `oj: vite.config: could not resolve "${id}" imported from ${importer}; kept as a bare import that must resolve when the bundled config loads\n`,
            );
          }
          return { id, external: true };
        }
        if (resolved.external) return { id: resolved.id, external: true };
        // Another resolver's virtual namespace is not ours to externalize.
        if (resolved.id.startsWith("\0")) return null;
        if (
          /\.(?:ts|tsx|mts|cts)$/.test(resolved.id) ||
          !/[\\/]node_modules[\\/]/.test(resolved.id) ||
          resolved.id.endsWith(".json")
        ) {
          return resolved.id;
        }
        return { id: pathToFileURL(resolved.id).href, external: true };
      },
    },
  };
}
function injectFileScopeVariablesRolldownPlugin() {
  return {
    name: "inject-file-scope-variables",
    transform: {
      filter: { id: /\.[cm]?[jt]sx?$/ },
      handler(code, id) {
        const inject =
          `const __vite_injected_original_dirname = ${JSON.stringify(dirname(id))};` +
          `const __vite_injected_original_filename = ${JSON.stringify(id)};` +
          `const __vite_injected_original_import_meta_url = ${JSON.stringify(pathToFileURL(id).href)};`;
        let injected;
        if (code.startsWith("#!")) {
          const nl = code.indexOf("\n");
          injected = nl === -1 ? code + "\n" + inject : code.slice(0, nl + 1) + inject + code.slice(nl + 1);
        } else {
          injected = inject + code;
        }
        return { code: injected, map: null };
      },
    },
  };
}

// Vite's bundleConfigFile, for whichever bundler the app's vite lineage ships
// (the same two byte-identical copies again): stock Vite bundles configs with
// esbuild, rolldown-vite with rolldown, and an app only carries the one its
// vite uses -- hard-requiring esbuild turned a rolldown-vite app's config
// failure into "Cannot find module 'esbuild'" (#215). Bundler SELECTION lives
// in here so both shipped copies pick identically: the bundler vite itself
// declares as a dependency wins over whichever happens to be installed (a
// rolldown-vite app with a hoisted esbuild must bundle the way its own
// `vite dev` would), and a missing preferred bundler falls back to the other.
// Returns { code, deps } (deps as the bundler reports them, resolvable
// against the app root), or null when NO bundler resolves -- the caller owns
// that error.
async function bundleViteConfigFile(configPath, appRoot) {
  const req = createRequire(appRoot + "/package.json");
  let vitePkgDir = null;
  try {
    vitePkgDir = dirname(req.resolve("vite/package.json"));
  } catch {}
  // The bundlers are vite's dependencies, not usually the app's own.
  const resolveSpec = (spec) => {
    try {
      return req.resolve(spec);
    } catch {}
    if (vitePkgDir) {
      try {
        return req.resolve(spec, { paths: [vitePkgDir] });
      } catch {}
    }
    return null;
  };
  let viteDeps = null;
  if (vitePkgDir) {
    try {
      viteDeps = JSON.parse(readFileSync(vitePkgDir + "/package.json", "utf8")).dependencies ?? null;
    } catch {}
  }
  const preferRolldown = !!(viteDeps && viteDeps.rolldown);
  let esbuildPath = preferRolldown ? null : resolveSpec("esbuild");
  let rolldownPath = esbuildPath ? null : resolveSpec("rolldown");
  if (!esbuildPath && !rolldownPath) esbuildPath = resolveSpec("esbuild");
  if (esbuildPath) {
    const esbuild = await import(pathToFileURL(esbuildPath).href);
    const result = await esbuild.build({
      entryPoints: [configPath],
      bundle: true,
      platform: "node",
      format: "esm",
      // Node's resolver, not esbuild's bundler defaults: `conditions` pins
      // "node" (import/require still apply per kind) and drops esbuild's
      // implicit "module" condition; `mainFields` skips "module" as Node does.
      conditions: ["node"],
      mainFields: ["main"],
      plugins: [externalizeDepsPlugin(), injectFileScopeVariablesPlugin()],
      write: false,
      sourcemap: false,
      metafile: true,
      logLevel: "silent",
      absWorkingDir: appRoot,
      define: CONFIG_BUNDLE_DEFINES,
    });
    return { code: result.outputFiles[0].text, deps: Object.keys(result.metafile?.inputs ?? {}) };
  }
  if (!rolldownPath) return null;
  const { rolldown } = await import(pathToFileURL(rolldownPath).href);
  const bundle = await rolldown({
    input: configPath,
    platform: "node",
    cwd: appRoot,
    // Node's resolver shape, as above (platform "node" already pins the
    // "node" condition in rolldown).
    resolve: { mainFields: ["main"] },
    transform: { define: CONFIG_BUNDLE_DEFINES },
    treeshake: false,
    // No tsconfig discovery for config files, as in Vite's bundleConfigFile.
    tsconfig: false,
    logLevel: "silent",
    plugins: [externalizeDepsRolldownPlugin(), injectFileScopeVariablesRolldownPlugin()],
  });
  let output;
  try {
    ({ output } = await bundle.generate({ format: "esm", sourcemap: false, codeSplitting: false }));
  } finally {
    await bundle.close();
  }
  const entry = output.find((c) => c.type === "chunk" && c.isEntry);
  return {
    code: entry.code,
    deps: output.flatMap((c) => (c.type === "chunk" ? c.moduleIds : [])).filter((m) => !m.startsWith("\0")),
  };
}

// A plugin appended LAST to the config handed to resolveConfig (enforce
// "post", both hooks `order: "post"`): Vite's own hook pipeline runs it at the
// very end of the config phase (getSortedPluginsByHook makes hook.order
// primary), so it observes the fully hook-merged config BEFORE Vite
// default-fills every environment's dev.createEnvironment
// (resolveDevEnvironmentOptions runs only after runConfigEnvironmentHook).
// That makes runner-backed detection resolveConfig's OWN single hook run —
// no re-run on the same plugin instances, no skip lists needed here — and it
// sees config-hook declarations (via the merged config.environments) and
// configEnvironment declarations (per environment, post-merge) alike.
// `fileBuildSsr`: the config FILE's own `build.ssr`. The single-eval flow
// hands the file's config to resolveConfig as the INLINE config
// (configFile: false), but Vite computes `configEnv.isSsrBuild` from the
// inline config alone (node.js resolveConfig: `isSsrBuild: command === "build"
// && !!config.build?.ssr`, before loadConfigFromFile) — so a file-set
// build.ssr must NOT ride the inline copy, or hooks see isSsrBuild true where
// real Vite gives false. Under real Vite the value re-enters the config right
// after the file loads (`config = mergeConfig(loadResult.config, config)`),
// BEFORE the config hooks run — the pre plugin below reattaches it at exactly
// that seam (runConfigHook, order "pre", first), so hooks, the environments.ssr
// default fill, and the base resolution all see it as they would under Vite.
// The one remaining divergence: a plugin's `apply(config, env)` filter runs
// before any hook and sees no build.ssr.
function detectionSentinel(fileBuildSsr) {
  let declared = false;
  let started = false;
  const sniff = (cfg) => {
    if (declaresRunnerEnvironment(cfg)) declared = true;
  };
  return {
    // Ordered FIRST (enforce "pre" + hook order "pre", prepended): marks that
    // resolveConfig's hook run began on these plugin instances — after this, a
    // resolveConfig failure must never re-run the hooks out of band — and
    // reattaches the file's build.ssr (above).
    prePlugin: {
      name: "oj:extraction-preamble",
      enforce: "pre",
      config: {
        order: "pre",
        handler() {
          started = true;
          if (fileBuildSsr !== undefined) return { build: { ssr: fileBuildSsr } };
        },
      },
    },
    plugin: {
      name: "oj:runner-environment-detection",
      enforce: "post",
      config: { order: "post", handler: sniff },
      configEnvironment: {
        order: "post",
        handler(name, envConfig) {
          if (envConfig && envConfig.dev && typeof envConfig.dev.createEnvironment === "function") {
            declared = true;
          }
        },
      },
    },
    declared: () => declared,
    // Whether resolveConfig got as far as running config hooks: a throw after
    // this point leaves side effects behind (run-once guards fired), so the
    // caller must consume the partial verdict instead of re-running hooks.
    started: () => started,
  };
}

// A deep copy of the config's PLAIN data (object literals and arrays), taken
// before resolveConfig runs any plugin hook: everything the emit later reads
// from the raw config (the resolve block for rawResolve, the ssr block, the
// scalars and shapes warnUnsupported inspects) must reflect the FILE's own
// content, not what a hook mutated in place. Functions, RegExps and class
// instances are kept by reference — warnUnsupported's `instanceof RegExp` and
// `typeof === "function"` checks must still see the real values, and plugin
// instances are not data to copy.
function snapshotPlainData(v, seen = new WeakMap()) {
  if (!v || typeof v !== "object") return v;
  const cached = seen.get(v);
  if (cached) return cached;
  if (Array.isArray(v)) {
    const out = [];
    seen.set(v, out);
    for (const x of v) out.push(snapshotPlainData(x, seen));
    return out;
  }
  const proto = Object.getPrototypeOf(v);
  if (proto !== Object.prototype && proto !== null) return v;
  const out = {};
  seen.set(v, out);
  for (const [k, x] of Object.entries(v)) out[k] = snapshotPlainData(x, seen);
  return out;
}

// The plugin host's plainCopy, so a kept run's records read as the host's
// own: plain data copied, functions, RegExps, class instances and the
// plugins of a `plugins` list kept by reference.
function hostCopy(v, seen = new WeakMap()) {
  if (!v || typeof v !== "object") return v;
  const cached = seen.get(v);
  if (cached) return cached;
  if (Array.isArray(v)) {
    const out = [];
    seen.set(v, out);
    for (const x of v) out.push(hostCopy(x, seen));
    return out;
  }
  const proto = Object.getPrototypeOf(v);
  if (proto !== Object.prototype && proto !== null) return v;
  const out = {};
  seen.set(v, out);
  const plugins = (x) => (Array.isArray(x) ? x.map(plugins) : x);
  for (const [k, x] of Object.entries(v)) out[k] = k === "plugins" ? plugins(x) : hostCopy(x, seen);
  return out;
}

// Start's router generator: its configResolved writes the route tree and
// names the paths oj reads before the host starts (recordStartRouterPaths),
// so a kept run runs it, and the host does not run it again.
const RUNS_IN_EXTRACTION = new Set(["tanstack:router-generator"]);

// The resolve's hooks on `p`, as the host's own resolve shows them to Vite
// (plugin-host.mjs resolveHooks): `config` and `configEnvironment` recorded
// (what they did: the config before and after, the answer, a throw) for the
// host to replay, so they run once; configResolved and applyToEnvironment
// hidden once the config hooks are done, the host running them where Vite
// does, right before configureServer.
function resolveHooks(p, records) {
  const handlerOf = (hook) =>
    typeof hook === "function" ? hook : hook && typeof hook.handler === "function" ? hook.handler : null;
  const wrap = (hook, fn) => (typeof hook === "function" ? fn : { ...hook, handler: fn });
  const config = handlerOf(p.config);
  const environment = handlerOf(p.configEnvironment);
  const recordConfig = async function (cfg, env) {
    const before = hostCopy(cfg);
    try {
      const returned = await config.call(this, cfg, env);
      records.config.set(p, { before, after: hostCopy(cfg), returned: returned === cfg ? null : hostCopy(returned) });
      return returned;
    } catch (e) {
      records.config.set(p, { before, after: hostCopy(cfg), returned: null, threw: e });
      throw e;
    }
  };
  const recordEnvironment = async function (name, options, env) {
    if (!records.environment.has(p)) records.environment.set(p, new Map());
    const before = hostCopy(options);
    try {
      const returned = await environment.call(this, name, options, env);
      records.environment
        .get(p)
        .set(name, { before, after: hostCopy(options), returned: returned === options ? null : hostCopy(returned) });
      return returned;
    } catch (e) {
      records.environment.get(p).set(name, { before, after: hostCopy(options), returned: null, threw: e });
      throw e;
    }
  };
  const hooks = {
    config: config ? wrap(p.config, recordConfig) : undefined,
    configEnvironment: environment ? wrap(p.configEnvironment, recordEnvironment) : undefined,
    configResolved: undefined,
    applyToEnvironment: undefined,
  };
  if (RUNS_IN_EXTRACTION.has(p.name)) {
    delete hooks.configResolved;
    records.configResolvedRan.add(p);
  }
  return hooks;
}

// The resolve's hooks swapped onto each plugin itself (the host's
// recordInPlace), so the list Vite hands the config hooks holds the real
// objects; a frozen plugin gets a stand-in instead (the host's
// recordingPlugin). A hidden hook reads as the plugin's own until the config
// hooks are done (a sibling may wrap one); one the plugin assigns meanwhile
// is held for the host. Returns the list to resolve and the undo.
function recordConfigHooks(plugins, records, phase) {
  const undo = [];
  const list = plugins.map((p) => {
    if (!p || typeof p !== "object") return p;
    const hooks = resolveHooks(p, records);
    const own = [];
    try {
      for (const [key, value] of Object.entries(hooks)) {
        const descriptor = Object.getOwnPropertyDescriptor(p, key);
        const enumerable = descriptor?.enumerable ?? false;
        const original = p[key];
        let assigned;
        let wasAssigned = false;
        const hidden = {
          get: () => (phase.hidden ? undefined : wasAssigned ? assigned : original),
          set: (v) => {
            assigned = v;
            wasAssigned = true;
          },
        };
        Object.defineProperty(
          p,
          key,
          value === undefined
            ? { ...hidden, configurable: true, enumerable }
            : { value, writable: true, configurable: true, enumerable },
        );
        own.push(() => {
          const now = Object.getOwnPropertyDescriptor(p, key);
          if (wasAssigned) {
            Object.defineProperty(p, key, { value: assigned, writable: true, configurable: true, enumerable });
          } else if (now && (now.get === hidden.get || (value !== undefined && now.value === value))) {
            if (descriptor) Object.defineProperty(p, key, descriptor);
            else delete p[key];
          }
          // Otherwise the plugin redefined the hook itself: it keeps that.
        });
      }
    } catch {
      for (const u of own.reverse()) {
        try {
          u();
        } catch {}
      }
      return Object.create(p, Object.fromEntries(Object.entries(hooks).map(([k, value]) => [k, { value }])));
    }
    undo.push(...own);
    return p;
  });
  return {
    list,
    undo: () => {
      for (const u of undo.reverse()) {
        try {
          u();
        } catch {}
      }
    },
  };
}

// Why Vite's own resolveConfig of the config threw, when it did.
let resolveFailure = null;
async function loadConfig() {
  let viteErr = null;
  // An error raised while vite's own loader RAN the config file (as opposed
  // to vite itself being unusable, which lands in viteErr).
  let loadErr = null;
  const resolvedVite = resolvePkg("vite");
  const vitePath = resolvedVite && esmEntry(resolvedVite, "vite");
  if (vitePath) {
    try {
      const vite = await import(pathToFileURL(vitePath).href);
      configHookContext.meta = pluginContextMeta(vite);
      // Vite evaluates the config file ONCE: resolveConfig itself calls
      // loadConfigFromFile and merges the inline config over the file's
      // (node.js resolveConfig: `config = mergeConfig(loadResult.config,
      // config)`). Mirror that single-eval flow — the file loaded first, its
      // config fed back through `configFile: false` — so the raw config and
      // the resolved one come from one evaluation. The old shape (resolveConfig
      // from the file, then loadConfigFromFile again for the raw copy) ran
      // module-level side effects twice, and the second load could fail alone,
      // leaving raw null and runner-backed detection silently false while the
      // resolved workerd sugar was still emitted.
      let loaded = null;
      if (typeof vite.loadConfigFromFile === "function") {
        try {
          // The configEnv Vite computes before the file loads: mode from the
          // inline config only, isSsrBuild from the inline config only (see
          // the emit below for the isSsrBuild rule): `vite build --ssr` sets
          // it, the file's own build.ssr never does.
          const configEnv = { mode, command, isSsrBuild: inlineSsrBuild(), isPreview: false };
          loaded =
            (await asNode(() =>
              vite.loadConfigFromFile(configEnv, configPath, appRoot, undefined, quietNativeLoaderLogger(vite)),
            )) ?? null;
        } catch (e) {
          loadErr = e;
        }
      }
      // resolveConfig runs the plugins' config hooks, so plugin-injected values
      // (e.g. TanStack Start's resolve.alias for `#tanstack-router-entry`) are
      // present. loadConfigFromFile only reads the raw user config and misses them.
      // Not when the raw load threw: Vite's resolveConfig loads the file with
      // the same loadConfigFromFile and lets its error out (config.ts: no
      // catch around `await loadConfigFromFile(...)`), so resolving from the
      // file would evaluate the config a second time, side effects and all,
      // into the same error. One evaluation, then the config's own error
      // (thrown below).
      if (!loadErr && typeof vite.resolveConfig === "function") {
        const singleEval = !!(loaded && loaded.config && typeof vite.mergeConfig === "function");
        // Hoisted OUT of the try: a resolveConfig throw mid-hook-run must not
        // discard the sentinel's partial verdict or the raw snapshot.
        let detect = null;
        let rawSnapshot = null;
        try {
          let resolved;
          if (singleEval) {
            // The plain-data subtrees the emit reads from the RAW config
            // (rawResolve, warnUnsupported), snapshotted BEFORE any hook runs:
            // mergeConfig shares untouched subobjects with loaded.config, so a
            // config hook that MUTATES the config in place (conditions.push)
            // would otherwise write into the object later emitted as raw.
            rawSnapshot = snapshotPlainData(loaded.config);
            // The file's config as it evaluated, its plugins the instances
            // themselves, for a host that takes this run over.
            const pristine = keepForHost ? hostCopy(loaded.config) : null;
            // The file's build.ssr is reattached by the sentinel only when
            // the command line set none: Vite merges the inline config over
            // the file's, so `--ssr <entry>` wins over the file's value.
            detect = detectionSentinel(cliInline?.build?.ssr === undefined ? loaded.config.build?.ssr : undefined);
            const inline = modeExplicit ? { root: appRoot, mode } : { root: appRoot };
            let merged = vite.mergeConfig(loaded.config, inline);
            merged.configFile = false;
            // The file's build.ssr must not ride the inline config (isSsrBuild
            // is computed from it; see detectionSentinel) — the sentinel's pre
            // plugin reattaches the value at Vite's own post-load merge seam.
            if (merged.build && merged.build.ssr !== undefined) {
              merged.build = { ...merged.build };
              delete merged.build.ssr;
            }
            const userPlugins = keepForHost
              ? await flattenPlugins(merged.plugins)
              : Array.isArray(merged.plugins)
                ? merged.plugins
                : [];
            const records = { config: new Map(), environment: new Map(), configResolvedRan: new Set() };
            // Hidden hooks show once the config hooks are done, as in the
            // host's resolve (`oj:config-hooks-done`, last of the post hooks).
            const phase = { hidden: false };
            const hooksDone = {
              name: "oj:config-hooks-done",
              enforce: "post",
              config: {
                order: "post",
                handler() {
                  phase.hidden = true;
                },
              },
            };
            const recorded = keepForHost
              ? recordConfigHooks(userPlugins, records, phase)
              : { list: userPlugins, undo: () => {} };
            merged.plugins = [detect.prePlugin, ...recorded.list, detect.plugin, ...(keepForHost ? [hooksDone] : [])];
            if (cliInline) merged = vite.mergeConfig(merged, cliInline);
            const unrecord = recorded.undo;
            unsetOjNodeEnvForResolve();
            try {
              resolved = await vite.resolveConfig(
                merged,
                command,
                mode,
                defaultNodeEnv,
                false,
                environmentBuildsBeforeCompat,
              );
            } finally {
              unrecord();
            }
            if (keepForHost && resolved) {
              const own = new Set([detect.prePlugin, detect.plugin, hooksDone]);
              const drop = (list) => {
                if (!Array.isArray(list)) return;
                for (let i = list.length - 1; i >= 0; i--) if (own.has(list[i])) list.splice(i, 1);
              };
              drop(resolved.plugins);
              for (const options of Object.values(resolved.environments ?? {})) drop(options?.plugins);
              // The host's own resolve is silent (its logger and logLevel):
              // the adopted config is too, so a cold start and a warm one
              // log alike. What this resolve printed is in the transcript.
              if (typeof vite.createLogger === "function") resolved.logger = vite.createLogger("silent");
              resolved.logLevel = "silent";
              keptRun = {
                configPath,
                command,
                mode: resolved.mode,
                config: pristine,
                dependencies: absDeps(loaded.dependencies),
                resolved,
                records,
              };
            }
          } else {
            const inline = { root: appRoot, configFile: configPath, ...(cliInline ?? {}) };
            const customLogger = quietNativeLoaderLogger(vite);
            if (customLogger) inline.customLogger = customLogger;
            if (modeExplicit) inline.mode = mode;
            unsetOjNodeEnvForResolve();
            resolved = await asNode(() =>
              vite.resolveConfig(inline, command, mode, defaultNodeEnv, false, environmentBuildsBeforeCompat),
            );
          }
          if (resolved) {
            // The raw user file, for the "not applied" warnings: the resolved
            // config carries Vite's defaults for every option (esbuild.jsxDev,
            // worker, ssr.resolve, cors.origin, terserOptions...), which are not
            // configuration oj is failing to honor.
            const raw = rawSnapshot ?? loaded?.config ?? null;
            if (raw == null) {
              // Loud, never silent: with no raw config, runner-backed detection
              // cannot run and the emit below withholds the resolved ssr sugar
              // and the resolved top-level conditions.
              warn(
                `could not load the raw config from ${configPath}; ` +
                  "runner-backed detection and ssr.resolve conditions are unavailable",
              );
            }
            return {
              config: resolved,
              raw,
              deps: absDeps(singleEval ? loaded.dependencies : resolved.configFileDependencies),
              // Decided inside resolveConfig's own hook run; null when the
              // sentinel could not ride along (the caller falls back to
              // detectSsrRunnerBacked on the raw config's plugin instances,
              // whose hooks never ran in this process then).
              runnerBacked: detect ? detect.declared() : null,
              merge: typeof vite.mergeConfig === "function" ? vite.mergeConfig : null,
            };
          }
        } catch (e) {
          // What fails Vite's createServer (its resolveConfig throws): the
          // dev server's restart checks it before replacing a running server.
          resolveFailure = e;
          if (detect && detect.started()) {
            // resolveConfig threw AFTER plugin config hooks began running on
            // these instances (a throwing configResolved, a mid-run hook
            // failure). Re-running the hooks out of band would double every
            // side effect (run-once guards break), so consume the sentinel's
            // partial verdict instead — loudly, naming the failure.
            warn(
              `resolveConfig failed after plugin config hooks ran (${(e && e.message) || e}); ` +
                "using the raw config and the partial runner-backed verdict",
            );
            return {
              config: loaded.config,
              raw: rawSnapshot ?? loaded.config,
              deps: absDeps(loaded.dependencies),
              // The sentinel's verdict is partial: a hook throwing BEFORE the
              // post-ordered sniff ran leaves declared() false even when the
              // raw config itself declares a runner environment (the CF shape:
              // environments.<name>.dev.createEnvironment in the file). OR in
              // the shape-only raw check — it runs no hook, so no side effect
              // doubles — instead of emitting a bare false negative.
              runnerBacked: detect.declared() || declaresRunnerEnvironment(loaded.config),
              merge: typeof vite.mergeConfig === "function" ? vite.mergeConfig : null,
            };
          }
          // No hook ran in this process: fall through to the raw loader below
          // (detection there runs the hooks once, on instances still unrun).
        }
      }
      if (loaded && loaded.config) {
        return {
          config: loaded.config,
          raw: loaded.config,
          deps: absDeps(loaded.dependencies),
          merge: typeof vite.mergeConfig === "function" ? vite.mergeConfig : null,
        };
      }
    } catch (e) {
      viteErr = e;
    }
  }
  // Reached with loadErr set when the config threw under vite's own loader
  // (nothing ran it again). That is the CONFIG's failure, exactly as `vite dev` would
  // report it (loadConfigFromFile logs and rethrows; Vite has no
  // alternate-bundler fallback): re-bundling below re-runs the same code into
  // the same error -- or, worse, succeeds under different bundling and hands
  // out a verdict the plugin host (which propagates the same way) will never
  // match. Terminal, with the real error, never the bundler ladder's.
  if (loadErr) throw loadErr;
  // The fallback loaders evaluate the config in THIS process: re-assert the
  // pre-load NODE_ENV (a resolveConfig attempt above may have unset it).
  if (!process.env.NODE_ENV) process.env.NODE_ENV = defaultNodeEnv;
  if (/\.(ts|tsx|mts|cts)$/.test(configPath)) {
    const bundled = await bundleViteConfigFile(configPath, appRoot);
    if (!bundled) {
      throw viteErr ?? new Error("no vite, esbuild, or rolldown available to load the TS vite.config");
    }
    // A unique path per process: the plugin host bundles the same config into
    // this directory concurrently at boot, and two writers on one filename made
    // either importer see a truncated bundle.
    const out = resolve(
      dirname(fileURLToPath(import.meta.url)),
      `oj-vite-config-${process.pid}-${Math.random().toString(36).slice(2)}.tmp.mjs`,
    );
    writeFileSync(out, bundled.code);
    configBundles.add(out);
    let m;
    try {
      m = await import(pathToFileURL(out).href);
    } finally {
      try {
        unlinkSync(out);
      } catch {}
    }
    const config = typeof m.default === "function" ? await m.default({ command, mode }) : m.default;
    return { config, raw: config, deps: absDeps(bundled.deps) };
  }
  const m = await import(pathToFileURL(configPath).href);
  const config = typeof m.default === "function" ? await m.default({ command, mode }) : m.default;
  return { config, raw: config, deps: relativeImportDeps(configPath) };
}

// A plain JS config loaded straight by Node has no bundler metafile to name its
// imports, so walk its relative `import` specifiers (Vite's
// configFileDependencies for the same file): the dev server restarts when one
// of those files changes, as it does for the config itself.
function relativeImportDeps(entry) {
  const seen = new Set();
  const stack = [entry];
  const spec = /(?:\bfrom\s*|\bimport\s*\(?\s*)["'](\.{1,2}\/[^"']+)["']/g;
  while (stack.length) {
    const file = stack.pop();
    if (seen.has(file)) continue;
    seen.add(file);
    let src;
    try {
      src = readFileSync(file, "utf8");
    } catch {
      continue;
    }
    for (const m of src.matchAll(spec)) {
      const dep = resolve(dirname(file), m[1]);
      if (!seen.has(dep) && existsSync(dep)) stack.push(dep);
    }
  }
  seen.delete(entry);
  return [...seen];
}

const VITE_CLIENT_ALIAS = /^\^\\\/\?@vite\\\/(env|client)$/;

// Vite's config loader warns, per incompatibility, that the config would
// not load under `configLoader: "native"`: advice for a Vite the app is not
// running, dropped at the logger. Not through VITE_CONFIG_NATIVE_IGNORE_WARNING
// in process.env (the plugin host's rule too): the config reads that
// environment (`loadEnv(mode, root, "")` gathers it whole), the host serves
// on this run's env and diffs it against the pre-config snapshot, and the
// variable carries Vite's own prefix, so it reached every build's
// `import.meta.env`.
function quietNativeLoaderLogger(vite) {
  if (typeof vite.createLogger !== "function") return undefined;
  const logger = vite.createLogger();
  const warn = logger.warn.bind(logger);
  logger.warn = (msg, options) => {
    if (typeof msg === "string" && msg.includes("configLoader: 'native'")) return;
    warn(msg, options);
  };
  return logger;
}

// The config's `define`, JSON-safe: a key defined `undefined` is replaced
// with the text `undefined` by Vite's define plugin (handleDefineValue), so
// it travels as that text, which the Rust side takes verbatim as it takes
// any string value; JSON alone would drop the key.
function extractDefine(define) {
  if (!define || typeof define !== "object") return null;
  const out = {};
  for (const [k, v] of Object.entries(define)) out[k] = v === undefined ? "undefined" : v;
  return out;
}

function extractAlias(alias) {
  const out = {};
  if (!alias) return out;
  const entries = Array.isArray(alias) ? alias.map((e) => [e.find, e.replacement]) : Object.entries(alias);
  for (const [find, replacement] of entries) {
    if (typeof replacement !== "string") continue;
    if (typeof find === "string") {
      if (out[find] == null) out[find] = replacement;
    } else if (find instanceof RegExp) {
      // Vite adds these two for its own client (config.ts clientAlias); oj serves
      // /@vite/client and /@vite/env itself, so they are not user aliases to warn about.
      if (VITE_CLIENT_ALIAS.test(find.source)) continue;
      // A RegExp find travels as oj_resolver::alias::regex_find encodes it,
      // and matches and replaces as Vite's alias plugin applies it.
      const key = `\u0000regex:${find.flags}:${find.source}`;
      if (out[key] == null) out[key] = replacement;
    }
  }
  return out;
}

function stringMap(obj) {
  if (!obj || typeof obj !== "object") return null;
  const out = {};
  for (const [k, v] of Object.entries(obj)) if (typeof v === "string") out[k] = v;
  return Object.keys(out).length ? out : null;
}

// A second reading of the values (the host's, after configResolved) says
// nothing the first one did not.
let quietWarnings = false;
const warn = (msg) => {
  if (!quietWarnings) emitStderr(`oj: vite.config: ${msg}\n`);
};

// http-proxy's target forms as one string: a URL instance or
// `{ protocol, host | hostname, port }` beside the plain string; null for
// anything else (a socket path, say).
function proxyTargetString(t) {
  if (typeof t === "string") return t;
  if (t instanceof URL) return t.href;
  if (t && typeof t === "object") {
    const host = typeof t.host === "string" ? t.host : typeof t.hostname === "string" ? t.hostname : null;
    if (host === null) return null;
    const protocol = typeof t.protocol === "string" ? t.protocol.replace(/:?$/, ":") : "http:";
    const port = t.port != null && t.port !== "" ? `:${t.port}` : "";
    return `${protocol}//${host}${port}`;
  }
  return null;
}

// http-proxy's `headers`: a number or boolean goes as Node sends it, its
// string; an array of those as one header, comma-joined, which http reads
// as the lines Node would send. Null when any value is some other shape.
function headerMap(obj) {
  if (!obj || typeof obj !== "object") return null;
  const scalar = (v) =>
    typeof v === "string" ? v : typeof v === "number" || typeof v === "boolean" ? String(v) : null;
  const out = {};
  for (const [k, v] of Object.entries(obj)) {
    const value = Array.isArray(v) ? (v.every((x) => scalar(x) !== null) ? v.map(scalar).join(", ") : null) : scalar(v);
    if (value === null) return null;
    out[k] = value;
  }
  return out;
}

// The entry options the extracted config carries (or names under `hosted`
// when their form cannot cross); any other http-proxy option (`auth`,
// `agent`, `timeout`, `ignorePath`...) only the host applies.
const PROXY_OPTIONS_CARRIED = new Set([
  "target",
  "changeOrigin",
  "ws",
  "secure",
  "rewriteWsOrigin",
  "followRedirects",
  "autoRewrite",
  "xfwd",
  "hostRewrite",
  "protocolRewrite",
  "cookieDomainRewrite",
  "cookiePathRewrite",
  "headers",
  "rewrite",
  "bypass",
  "configure",
]);

function extractProxy(proxy) {
  if (!proxy || typeof proxy !== "object") return null;
  const out = {};
  for (const [ctx, v] of Object.entries(proxy)) {
    if (typeof v === "string") {
      out[ctx] = v;
    } else if (v && typeof v === "object" && v.target && ["string", "object"].includes(typeof v.target)) {
      // A target the string cannot name (a socket path) is "": the host,
      // kept for it, runs the entry from the app's own config.
      const entry = { target: proxyTargetString(v.target) ?? "" };
      if (typeof v.changeOrigin === "boolean") entry.changeOrigin = v.changeOrigin;
      if (typeof v.ws === "boolean") entry.ws = v.ws;
      if (typeof v.secure === "boolean") entry.secure = v.secure;
      if (typeof v.rewriteWsOrigin === "boolean") entry.rewriteWsOrigin = v.rewriteWsOrigin;
      // http-proxy's opt-in redirect and cookie handling, which the built-in
      // proxy applies too.
      for (const key of ["followRedirects", "autoRewrite", "xfwd"]) {
        if (typeof v[key] === "boolean") entry[key] = v[key];
      }
      for (const key of ["hostRewrite", "protocolRewrite"]) {
        if (typeof v[key] === "string") entry[key] = v[key];
      }
      for (const key of ["cookieDomainRewrite", "cookiePathRewrite"]) {
        if (typeof v[key] === "string" || v[key] === false) entry[key] = v[key];
        else if (v[key] && typeof v[key] === "object") {
          const map = stringMap(v[key]);
          if (map) entry[key] = map;
        }
      }
      const headers = headerMap(v.headers);
      if (headers) entry.headers = headers;
      // A `{from, to}` rewrite (the built-in proxy's own form) crosses as is.
      if (v.rewrite && typeof v.rewrite === "object") {
        const { from, to } = v.rewrite;
        if (typeof from === "string" && typeof to === "string") entry.rewrite = { from, to };
      }
      // The options only the plugin host can apply: a target that is not a
      // string, a function (or any form the entry did not carry: `secure: 0`
      // is http-proxy's false, not the entry's), an option the entry does not
      // carry at all. oj keeps the host for an entry that has one; the host
      // runs it from the app's own config. Inherited options count, as
      // http-proxy reads them.
      const hosted = [];
      if (typeof v.target !== "string") hosted.push("target");
      for (const key in v) {
        if (key === "target" || v[key] === undefined) continue;
        if (!PROXY_OPTIONS_CARRIED.has(key)) hosted.push(key);
        else if (!(key in entry) && !(["rewrite", "bypass", "configure"].includes(key) && !v[key])) hosted.push(key);
      }
      if (hosted.length) entry.hosted = hosted;
      // A FUNCTION `rewrite` cannot cross this JSON config bridge, but it is no
      // longer dropped: when a plugin host runs it hosts the single
      // `server.proxy` from the app's real (un-serialized) config, where the
      // function is intact, for both the browser and the worker's outbound
      // fetch. Only a plain app with no plugin host still falls back to the
      // {from,to} form. `bypass` runs on the plugin host proxy; `configure`
      // needs http-proxy (bundled into Vite, usually not resolvable), so be
      // honest that it applies only when http-proxy is available.
      if (typeof v.bypass === "function") {
        warn(
          `server.proxy["${ctx}"].bypass is a function; applied by the plugin host proxy, not the built-in fallback proxy`,
        );
      }
      if (typeof v.configure === "function") {
        warn(
          `server.proxy["${ctx}"].configure is a function; applied only when http-proxy is resolvable (the built-in fallback proxy cannot run it)`,
        );
      }
      out[ctx] = entry;
    }
  }
  return Object.keys(out).length ? out : null;
}

function extractOptimizeDeps(od, rawOd) {
  if (!od || typeof od !== "object") return null;
  const strArr = (v) =>
    typeof v === "string" ? [v] : Array.isArray(v) ? v.filter((x) => typeof x === "string") : undefined;
  const out = {};
  const inc = strArr(od.include);
  const exc = strArr(od.exclude);
  const ent = strArr(od.entries);
  const interop = strArr(od.needsInterop);
  if (inc) out.include = inc;
  if (exc) out.exclude = exc;
  if (ent) out.entries = ent;
  if (interop) out.needsInterop = interop;
  if (typeof od.force === "boolean") out.force = od.force;
  // The RESOLVED config always carries noDiscovery (false by default), and
  // adopting the default would force-enable full dep auto-discovery for every
  // app; only a value the user wrote (visible in the raw config) crosses. A
  // config()-hook-set value is missed by this gate, the safe direction.
  if (typeof od.noDiscovery === "boolean" && typeof rawOd?.noDiscovery === "boolean") {
    out.noDiscovery = od.noDiscovery;
  }
  // Resolved to Vite's default (true) when unset, which is oj's default too.
  if (typeof od.holdUntilCrawlEnd === "boolean") out.holdUntilCrawlEnd = od.holdUntilCrawlEnd;
  for (const key of ["esbuildOptions", "rolldownOptions"]) {
    if (od[key] && typeof od[key] === "object") out[key] = markFunctions(od[key]);
  }
  return Object.keys(out).length ? out : null;
}

// `build` values oj's build honors. `resolveConfig` returns Vite's defaults for
// anything the user left unset (outDir "dist", minify "oxc", sourcemap false,
// cssCodeSplit true, target "baseline-widely-available"); the boolean/string
// shapes oj adopts match its own defaults for those, and the special target
// names (which rolldown's transform does not parse) are skipped so oj's default
// lowering stands.
// A `build.target` / `build.cssTarget` value: an engine string, a list of
// them, or `false` (no lowering); anything else is left out (undefined).
function extractTarget(t) {
  if (typeof t === "string") return t;
  if (Array.isArray(t)) return t.filter((x) => typeof x === "string");
  if (t === false) return false;
  return undefined;
}
function extractBuild(b) {
  if (!b || typeof b !== "object") return null;
  const out = {};
  if (typeof b.outDir === "string") out.outDir = b.outDir;
  if (typeof b.sourcemap === "boolean" || typeof b.sourcemap === "string") out.sourcemap = b.sourcemap;
  if (typeof b.minify === "boolean" || typeof b.minify === "string") out.minify = b.minify;
  if (typeof b.cssCodeSplit === "boolean") out.cssCodeSplit = b.cssCodeSplit;
  // `false` travels as written: no lowering at all (oj_config's BuildTarget::Off).
  const target = extractTarget(b.target);
  if (target !== undefined) out.target = target;
  const cssTarget = extractTarget(b.cssTarget);
  if (cssTarget !== undefined) out.cssTarget = cssTarget;
  if (typeof b.cssMinify === "boolean" || typeof b.cssMinify === "string") out.cssMinify = b.cssMinify;
  if (typeof b.emptyOutDir === "boolean") out.emptyOutDir = b.emptyOutDir;
  if (b.modulePreload === false) out.modulePreload = false;
  else if (b.modulePreload && typeof b.modulePreload === "object") {
    if (typeof b.modulePreload.resolveDependencies === "function") {
      warn("build.modulePreload.resolveDependencies is a function and cannot be applied");
    }
    if (typeof b.modulePreload.polyfill === "boolean") out.modulePreload = { polyfill: b.modulePreload.polyfill };
  }
  if (typeof b.ssr === "string" || typeof b.ssr === "boolean") out.ssr = b.ssr;
  if (typeof b.ssrManifest === "string" || typeof b.ssrManifest === "boolean") out.ssrManifest = b.ssrManifest;
  if (typeof b.copyPublicDir === "boolean") out.copyPublicDir = b.copyPublicDir;
  if (typeof b.manifest === "string" || typeof b.manifest === "boolean") out.manifest = b.manifest;
  if (typeof b.cssMinify === "boolean" || typeof b.cssMinify === "string") out.cssMinify = b.cssMinify;
  if (typeof b.assetsDir === "string") out.assetsDir = b.assetsDir;
  if (typeof b.reportCompressedSize === "boolean") out.reportCompressedSize = b.reportCompressedSize;
  if (typeof b.chunkSizeWarningLimit === "number") out.chunkSizeWarningLimit = b.chunkSizeWarningLimit;
  if (b.write === false) out.write = false;
  if (b.watch && typeof b.watch === "object") out.watch = {};
  if (b.license && b.license !== false) out.license = true;
  // Resolved defaults (cssTarget = target, commonjsOptions = { include:
  // [/node_modules/], extensions: [".js", ".cjs"] }) are not user choices.
  if (b.cssTarget !== undefined && JSON.stringify(b.cssTarget) !== JSON.stringify(b.target))
    out.cssTarget = b.cssTarget;
  const cjs = b.commonjsOptions;
  if (cjs && typeof cjs === "object") {
    const extra = Object.keys(cjs).filter((k) => k !== "include" && k !== "extensions");
    const defaultInclude =
      Array.isArray(cjs.include) && cjs.include.length === 1 && String(cjs.include[0]) === "/node_modules/";
    const defaultExt = JSON.stringify(cjs.extensions) === JSON.stringify([".js", ".cjs"]);
    if (extra.length || !defaultInclude || !defaultExt) out.commonjsOptions = {};
  }
  if (b.lib && typeof b.lib === "object") {
    const lib = {};
    const e = b.lib.entry;
    const isStrList = (v) => Array.isArray(v) && v.every((s) => typeof s === "string");
    const isStrMap = (v) =>
      v && typeof v === "object" && !Array.isArray(v) && Object.values(v).every((s) => typeof s === "string");
    if (typeof e === "string" || isStrList(e) || isStrMap(e)) lib.entry = e;
    if (typeof b.lib.name === "string") lib.name = b.lib.name;
    if (isStrList(b.lib.formats)) lib.formats = b.lib.formats;
    if (typeof b.lib.fileName === "string") lib.fileName = b.lib.fileName;
    else if (typeof b.lib.fileName === "function")
      warn("build.lib.fileName is a function and cannot be applied; the default file name is used");
    if (typeof b.lib.cssFileName === "string") lib.cssFileName = b.lib.cssFileName;
    if (lib.entry) out.lib = lib;
    else warn("build.lib.entry is required when build.lib is set");
  }
  return Object.keys(out).length ? out : null;
}

// rollup/rolldown options travel as JSON. A function (manualChunks, *FileNames,
// external) or RegExp cannot; mark them so oj warns instead of silently
// dropping the option. A RegExp keeps its flags: `/^@scope\//i` must still
// match case-insensitively once oj rebuilds it (oj_config::js_regex_of).
function markFunctions(v) {
  if (typeof v === "function") return "__oj_fn__";
  if (v instanceof RegExp) return { __oj_regex__: v.source, flags: v.flags };
  if (Array.isArray(v)) return v.map(markFunctions);
  if (v && typeof v === "object") {
    const out = {};
    for (const [k, x] of Object.entries(v)) out[k] = markFunctions(x);
    return out;
  }
  return v;
}

const JSX_ESBUILD_KEYS = ["jsx", "jsxImportSource", "jsxFactory", "jsxFragment"];
// `oxc.jsx` and `oxc.jsxInject` (the text vite:oxc prepends to every module
// it lowers); the `development` flag Vite resolves into `jsx` is not a choice.
function extractOxc(oxc) {
  if (!oxc || typeof oxc !== "object") return null;
  const out = {};
  const jsx = oxc.jsx && typeof oxc.jsx === "object" ? oxc.jsx : null;
  if (jsx) {
    const j = {};
    for (const k of ["runtime", "importSource", "pragma", "pragmaFrag"]) {
      if (typeof jsx[k] === "string") j[k] = jsx[k];
    }
    if (Object.keys(j).length) out.jsx = j;
  }
  if (typeof oxc.jsxInject === "string") out.jsxInject = oxc.jsxInject;
  return Object.keys(out).length ? out : null;
}
function extractEsbuild(es) {
  if (!es || typeof es !== "object") return null;
  const out = {};
  for (const k of [...JSX_ESBUILD_KEYS, "jsxInject"]) if (typeof es[k] === "string") out[k] = es[k];
  return Object.keys(out).length ? out : null;
}

// Vite's `json` block as resolved (`namedExports`, `stringify`: a boolean or
// "auto"), which decides what a JSON module exports and how.
function extractJson(json) {
  if (!json || typeof json !== "object") return null;
  const out = {};
  if (typeof json.namedExports === "boolean") out.namedExports = json.namedExports;
  if (typeof json.stringify === "boolean" || json.stringify === "auto") out.stringify = json.stringify;
  return Object.keys(out).length ? out : null;
}

// The `build` values each environment resolved to, which Vite's build takes
// per environment (`environments.ssr.build.minify` is false where the
// client's is "oxc"), and the environment's `input` (`environments.<name>.input`,
// the client's filled from the top-level `input`). The shape the direct
// loader gives `environments`, so the Rust readers of
// `environments.<name>.build.<field>` serve both.
// `own` is the environment's build as it resolved BEFORE config.ts's
// ssrEmitAssets back-compat (see environmentBuildsBeforeCompat): that step
// overwrites `environments.ssr.build.emitAssets` with the TOP-LEVEL
// `build.ssrEmitAssets || build.emitAssets` of this single resolve, losing
// an environment-declared `true`. Vite's builder resolves the ssr
// environment again on its own build options, where the same step reads
// the environment's own value (`ssrEmitAssets ?? own ?? inherited ?? false`,
// the value `own` holds), so that is what travels.
const ENVIRONMENT_BUILD_FLAGS = ["copyPublicDir", "cssCodeSplit", "emptyOutDir", "emitAssets"];
// The `worker` keys a build applies (`plugins` run in the worker's own
// container, not through the extraction).
const WORKER_KEYS_APPLIED = ["format", "rolldownOptions", "rollupOptions", "plugins"];

// `worker.rolldownOptions` as written (`rollupOptions` is Vite's older
// name), functions marked so oj can warn about the ones it cannot call.
function extractWorkerRolldownOptions(worker) {
  const value = worker?.rolldownOptions ?? worker?.rollupOptions ?? null;
  return value && typeof value === "object" ? markFunctions(value) : null;
}

function extractEnvironmentBuild(b, own) {
  if (!b || typeof b !== "object") return null;
  const out = {};
  if (typeof b.sourcemap === "boolean" || typeof b.sourcemap === "string") out.sourcemap = b.sourcemap;
  if (typeof b.minify === "boolean" || typeof b.minify === "string") out.minify = b.minify;
  if (typeof b.outDir === "string") out.outDir = b.outDir;
  if (typeof b.assetsDir === "string") out.assetsDir = b.assetsDir;
  if (typeof b.manifest === "boolean" || typeof b.manifest === "string") out.manifest = b.manifest;
  for (const k of ENVIRONMENT_BUILD_FLAGS) if (typeof b[k] === "boolean") out[k] = b[k];
  if (own && typeof own.emitAssets === "boolean") out.emitAssets = own.emitAssets;
  const target = extractTarget(b.target);
  if (target !== undefined) out.target = target;
  // The resolved cssTarget (the environment's own, the top level's, else
  // its target) travels whole: oj reads it before the environment's target.
  const cssTarget = extractTarget(b.cssTarget);
  if (cssTarget !== undefined) out.cssTarget = cssTarget;
  if (typeof b.cssMinify === "boolean" || typeof b.cssMinify === "string") out.cssMinify = b.cssMinify;
  if (typeof b.assetsInlineLimit === "number") out.assetsInlineLimit = b.assetsInlineLimit;
  return Object.keys(out).length ? out : null;
}
// A `patchConfig` for vite.resolveConfig (its internal sixth argument, run
// on the resolved config before the ssrEmitAssets back-compat and before
// the plugins resolve): keeps every environment's build options as they
// resolved, on the config itself (not enumerable: the config is spread and
// serialized elsewhere), for extractEnvironments.
const ENVIRONMENT_BUILDS = Symbol("oj.environmentBuilds");
function environmentBuildsBeforeCompat(resolved) {
  const builds = {};
  for (const [name, options] of Object.entries(resolved?.environments ?? {})) {
    if (options?.build && typeof options.build === "object") builds[name] = { ...options.build };
  }
  const keep = { value: builds, enumerable: false, configurable: true };
  Object.defineProperty(resolved, ENVIRONMENT_BUILDS, keep);
  if (resolved?.environments && typeof resolved.environments === "object") {
    Object.defineProperty(resolved.environments, ENVIRONMENT_BUILDS, keep);
  }
}
function extractEnvironments(environments, ownBuilds = environments?.[ENVIRONMENT_BUILDS]) {
  if (!environments || typeof environments !== "object") return null;
  const out = {};
  for (const [name, env] of Object.entries(environments)) {
    if (!env || typeof env !== "object") continue;
    const one = {};
    const build = extractEnvironmentBuild(env.build, ownBuilds?.[name]);
    if (build) one.build = build;
    if (env.input != null) one.input = markFunctions(env.input);
    if (Object.keys(one).length) out[name] = one;
  }
  return Object.keys(out).length ? out : null;
}

// An environment's resolved `resolve.dedupe`, whole: the top-level list, the
// config file's `environments.<name>.resolve.dedupe` and what plugins'
// `configEnvironment` hooks add (TanStack Start's React and router, for the
// client and for ssr). The merge drops what the environment already lists.
function extractEnvironmentDedupe(c, name) {
  const list = c.environments?.[name]?.resolve?.dedupe;
  const own = Array.isArray(list) ? list.filter((x) => typeof x === "string") : [];
  return own.length ? own : null;
}

// `ssr.noExternal`/`external` entries: strings and globs pass through, RegExps
// become `{ regex }`, `true` stays `true`.
function extractSsr(ssr, ssrEnvironment) {
  // Vite treats `ssr.*` as sugar for `environments.ssr.*`; the environment
  // spelling wins where both name the same option.
  const envResolve = ssrEnvironment && typeof ssrEnvironment === "object" ? ssrEnvironment.resolve : null;
  const merged = { ...(ssr && typeof ssr === "object" ? ssr : {}) };
  if (envResolve || merged.resolve) merged.resolve = { ...(merged.resolve ?? {}), ...(envResolve ?? {}) };
  ssr = Object.keys(merged).length ? merged : null;
  if (!ssr) return null;
  const list = (v) => {
    if (v === true) return true;
    const arr = Array.isArray(v) ? v : v == null ? [] : [v];
    const out = [];
    for (const e of arr) {
      if (typeof e === "string") out.push(e);
      else if (e instanceof RegExp) out.push({ regex: e.source, flags: e.flags });
    }
    return out;
  };
  const out = {};
  const ne = list(ssr.noExternal);
  const ex = list(ssr.external);
  if (ne === true || (Array.isArray(ne) && ne.length)) out.noExternal = ne;
  if (ex === true || (Array.isArray(ex) && ex.length)) out.external = ex;
  if (typeof ssr.target === "string") out.target = ssr.target;
  // The ssr environment's resolve.builtins (createIsBuiltin's input): strings,
  // and RegExps as their source and flags.
  if (Array.isArray(envResolve?.builtins)) {
    out.builtins = envResolve.builtins
      .map((b) => (typeof b === "string" ? b : b instanceof RegExp ? { regex: b.source, flags: b.flags } : null))
      .filter((b) => b !== null);
  }
  const res = extractResolve(ssr.resolve);
  if (res) out.resolve = res;
  return Object.keys(out).length ? out : null;
}
// Whether an environment is "runner-backed": its modules execute in a
// plugin-driven runtime (e.g. the Cloudflare plugin's workerd
// DevEnvironments), not in oj's own Node SSR runner. Vite-shaped rule:
// conditions never cross runtimes — the ssr environment's `resolve.conditions`
// then describe THAT runtime and Node-executing consumers (the Start loader,
// the unbundled SSR resolver) must take Vite's Node server defaults instead.
//
// The signal is Vite's own declaration mechanism, decided at config-extraction
// time (before the plugin host is up, so oj can build the loader's env): a
// plugin that drives its own dev runtime DECLARES it by returning
// `environments.<name>.dev.createEnvironment` from its `config` hook (the
// user's raw config may declare one directly). Vite's resolveConfig runs those
// hooks and merges each return into the user config (runConfigHook:
// `conf = mergeConfig(conf, res)`, so later hooks see earlier merges) and only
// LATER default-fills every environment's `dev.createEnvironment`
// (resolveDevEnvironmentOptions), so the merged PRE-default-fill config
// carries exactly the user's and the plugins' declarations. The RESOLVED
// config is useless here: after the fill, presence says nothing.
const declaresRunnerEnvironment = (cfg) =>
  !!cfg &&
  typeof cfg === "object" &&
  Object.values(cfg.environments ?? {}).some((e) => e && e.dev && typeof e.dev.createEnvironment === "function");

// Plugins whose `config` hooks this out-of-band re-run must not execute: the
// exact rule a Start plugin host applies when IT re-runs config hooks on
// fresh instances (native-plugins.mjs `isReimplemented`) — the framework
// plugins oj reimplements natively never ran hooks under oj, and their config
// hooks have side effects that fight oj's own lifecycle (the TanStack router
// plugin's config hook starts its route generator) — plus the dev-tooling
// plugins the plugin host refuses outright (plugin-host.mjs
// OJ_UNSUPPORTED_PLUGIN_NAMES: vite-plugin-checker spawns a tsc/eslint
// worker). Tradeoff, stated plainly: a skipped hook is never run, so an
// `environments` declaration it WOULD return is invisible to this detection
// (a return cannot be captured without running the hook). That is acceptable:
// the skipped set is oj-reimplemented framework plugins, whose runtimes oj
// itself provides, and dev-only tooling, which declares no environments. The
// Cloudflare plugins match neither rule, so their declaration is seen.
const SIDE_EFFECTFUL_CONFIG_PLUGIN_NAMES = new Set(["vite-plugin-checker"]);
const skipsConfigHook = (p) => {
  const name = (p && p.name) || "";
  return isReimplemented(name) || SIDE_EFFECTFUL_CONFIG_PLUGIN_NAMES.has(name);
};

// Vite's BasicMinimalPluginContext surface, enough for a config hook to speak;
// the meta is the app's Vite's once loadConfig imported it, as the host's is.
const configHookContext = {
  meta: pluginContextMeta(null),
  debug() {},
  info() {},
  warn(m) {
    warn(typeof m === "string" ? m : (m && m.message) || String(m));
  },
  error(m) {
    throw m instanceof Error ? m : new Error((m && m.message) || String(m));
  },
};

async function detectSsrRunnerBacked(raw, configEnv, merge = mergeConfigLite) {
  if (!raw || typeof raw !== "object") return false;
  if (declaresRunnerEnvironment(raw)) return true;
  const env = {
    command: configEnv?.command ?? "serve",
    mode: configEnv?.mode ?? "development",
    isSsrBuild: configEnv?.isSsrBuild ?? false,
    isPreview: false,
  };
  // Vite's config.ts, mirrored on the raw config's own fresh plugin instances.
  // This port runs ONLY on the paths where resolveConfig never ran (the esbuild
  // and plain-import config loaders, or an app Vite too old to resolve): on the
  // resolveConfig path the detection sentinel rode Vite's own single hook run,
  // so no plugin instance ever has its config hooks run twice. Mechanics:
  // asyncFlatten the plugin list (a factory may return an array, possibly
  // promised), drop falsy entries, filter by `apply(config, env)` /
  // `apply === command` (filterPlugin), order by `enforce` (sortUserPlugins),
  // then by the config hook's own `order` (getSortedPluginsByHook), and call
  // each `handler.call(ctx, config, env)`, merging every return into the
  // running config so later hooks see earlier merges (runConfigHook).
  let list;
  try {
    list = await flattenPlugins(raw.plugins);
  } catch {
    return false;
  }
  const applyConfig = { ...raw, mode: env.mode };
  list = list.filter((p) => {
    if (!p.apply) return true;
    try {
      return typeof p.apply === "function" ? !!p.apply(applyConfig, env) : p.apply === env.command;
    } catch {
      return false;
    }
  });
  const enforceRank = (p) => (p.enforce === "pre" ? -1 : p.enforce === "post" ? 1 : 0);
  const hookRank = (h) => (h && typeof h === "object" ? (h.order === "pre" ? -1 : h.order === "post" ? 1 : 0) : 0);
  // Vite's getSortedPluginsByHook walks the enforce-sorted plugin list and
  // splices `order: "pre"` hooks to the very FRONT of the result (and "post"
  // to the very back): the hook's own order is PRIMARY, enforce only orders
  // plugins within one order band (an enforce-pre plugin's plain hook runs
  // AFTER a plain plugin's order-pre hook).
  const hooksOf = (hookName) => {
    const withHook = list
      .map((p, i) => ({ p, i, hook: p[hookName] }))
      .filter((e) => e.hook && (typeof e.hook === "function" || typeof e.hook.handler === "function"));
    withHook.sort((a, b) => hookRank(a.hook) - hookRank(b.hook) || enforceRank(a.p) - enforceRank(b.p) || a.i - b.i);
    return withHook;
  };
  let conf = { ...raw, plugins: list };
  for (const { p, hook } of hooksOf("config")) {
    if (skipsConfigHook(p)) continue;
    const handler = typeof hook === "object" ? hook.handler : hook;
    let res;
    try {
      res = await handler.call(configHookContext, conf, env);
    } catch (e) {
      // A hook error (a throw, or the hook calling this.error) must not fail
      // extraction, but it IS a real failure of that plugin's evaluation:
      // Vite aborts here, oj deliberately degrades to no-declaration from
      // this plugin — loudly, naming it.
      warn(`config hook of plugin "${p.name ?? "?"}" failed during extraction: ${(e && e.message) || e}`);
      continue;
    }
    if (res && res !== conf) {
      conf = merge(conf, res);
      // Vite resolves the plugin list once; every hook sees the same array.
      conf.plugins = list;
    }
  }
  if (declaresRunnerEnvironment(conf)) return true;
  // Vite fills the implicit environments after the config hooks (resolveConfig:
  // `config.environments ??= {}`, then the ssr and client entries), and only
  // then runs every plugin's configEnvironment hook once per environment name,
  // merging each return into that environment (runConfigEnvironmentHook) —
  // still BEFORE the default dev.createEnvironment fill, so a factory declared
  // here is a real declaration. Same skip lists and per-hook guard as above.
  const environments = { ...(conf.environments ?? {}) };
  const isBuild = env.command === "build";
  if (!environments.ssr && (!isBuild || conf.ssr || conf.build?.ssr)) environments.ssr = {};
  if (!environments.client) environments.client = {};
  for (const { p, hook } of hooksOf("configEnvironment")) {
    if (skipsConfigHook(p)) continue;
    const handler = typeof hook === "object" ? hook.handler : hook;
    for (const name of Object.keys(environments)) {
      let res;
      try {
        res = await handler.call(configHookContext, name, environments[name], {
          ...env,
          isSsrTargetWebworker: conf.ssr?.target === "webworker" && name === "ssr",
        });
      } catch (e) {
        warn(`configEnvironment hook of plugin "${p.name ?? "?"}" failed during extraction: ${(e && e.message) || e}`);
        continue;
      }
      if (res) environments[name] = merge(environments[name], res);
    }
  }
  return declaresRunnerEnvironment({ environments });
}

// Here: the fallback merge when the app's own vite.mergeConfig is unavailable
// (the esbuild and plain-import loaders).
//

// `assetsInclude`: a string glob, a RegExp, or an array of either (Vite's
// createFilter input), read off the RAW config: the resolved one holds the
// function Vite made of it. A RegExp travels as its source and flags.
function extractAssetsInclude(v) {
  const list = Array.isArray(v) ? v : v != null ? [v] : [];
  const out = list
    .map((e) => (typeof e === "string" ? e : e instanceof RegExp ? { regex: e.source, flags: e.flags } : null))
    .filter((e) => e !== null);
  return out.length ? out : null;
}
function extractResolve(r) {
  if (!r || typeof r !== "object") return null;
  const out = {};
  const strArr = (v) => (Array.isArray(v) ? v.filter((x) => typeof x === "string") : null);
  for (const k of ["extensions", "mainFields", "conditions", "externalConditions"]) {
    const v = strArr(r[k]);
    if (v && v.length) out[k] = v;
  }
  if (typeof r.preserveSymlinks === "boolean") out.preserveSymlinks = r.preserveSymlinks;
  return Object.keys(out).length ? out : null;
}
// `server.watch.ignored` is anymatch-shaped: a string, RegExp, function, or an
// array mixing them. Keep the string globs, in an array.
function extractWatchIgnored(ignored) {
  const list = Array.isArray(ignored) ? ignored : ignored != null ? [ignored] : [];
  const globs = list.filter((x) => typeof x === "string");
  return globs.length ? globs : null;
}
function extractServerFlags(s, legacy, appType) {
  const out = {};
  if (appType === "spa" || appType === "mpa" || appType === "custom") out.appType = appType;
  if (s && typeof s === "object") {
    if (typeof s.strictPort === "boolean") out.strictPort = s.strictPort;
    // Vite admits `open: true | string`; oj opens the served url in both cases.
    if (s.open === true || typeof s.open === "string") out.open = true;
    else if (s.open === false) out.open = false;
    // server.hmr object options reach the served client (Vite's clientInjections).
    if (s.hmr && typeof s.hmr === "object") {
      const h = {};
      for (const k of ["path", "host", "protocol"]) if (typeof s.hmr[k] === "string") h[k] = s.hmr[k];
      for (const k of ["port", "clientPort", "timeout"]) if (typeof s.hmr[k] === "number") h[k] = s.hmr[k];
      if (typeof s.hmr.overlay === "boolean") h.overlay = s.hmr.overlay;
      if (Object.keys(h).length) out.hmr = h;
    }
    if (s.fs && typeof s.fs === "object") {
      if (typeof s.fs.strict === "boolean") out.fsStrict = s.fs.strict;
      if (Array.isArray(s.fs.deny)) out.fsDeny = s.fs.deny.filter((x) => typeof x === "string");
    }
    // server.forwardConsole: boolean, or {unhandledErrors?, logLevels?} (Vite 8).
    if (typeof s.forwardConsole === "boolean") out.forwardConsole = s.forwardConsole;
    else if (s.forwardConsole && typeof s.forwardConsole === "object") {
      const fc = {};
      if (typeof s.forwardConsole.unhandledErrors === "boolean") fc.unhandledErrors = s.forwardConsole.unhandledErrors;
      if (Array.isArray(s.forwardConsole.logLevels))
        fc.logLevels = s.forwardConsole.logLevels.filter((x) => typeof x === "string");
      out.forwardConsole = fc;
    }
    if (s.warmup && typeof s.warmup === "object") {
      const warmup = {};
      for (const key of ["clientFiles", "ssrFiles"]) {
        const files = Array.isArray(s.warmup[key]) ? s.warmup[key].filter((x) => typeof x === "string") : [];
        if (files.length) warmup[key] = files;
      }
      // The resolved default is empty arrays on every config; only user lists
      // cross (mirrors the hmr handling above).
      if (Object.keys(warmup).length) out.warmup = warmup;
    }
    // server.watch.ignored: string globs only (RegExp/functions cannot cross the bridge).
    if (s.watch && typeof s.watch === "object" && s.watch.ignored != null) {
      const raw = Array.isArray(s.watch.ignored) ? s.watch.ignored : [s.watch.ignored];
      const ignored = raw.filter((x) => typeof x === "string");
      if (ignored.length) out.watch = { ignored };
      if (ignored.length !== raw.length) {
        warn("server.watch.ignored RegExp or function entries are not applied (string globs are)");
      }
    }
    // server.https: node tls options. PEM strings and Buffers cross the
    // bridge (an array joins into node's chain form, which is concatenated
    // PEM); a plugin-set Buffer (basic-ssl) decodes as utf8; a string
    // without PEM armor is a file path, read like Vite's readFileIfExists
    // (cwd-relative — the extract job runs at the app root — falling back
    // to the raw value). `pfx` is a binary container rustls does not read,
    // and `true` carries no certificate, so both only warn.
    if (s.https && typeof s.https === "object") {
      const pem = (v) => {
        const parts = (Array.isArray(v) ? v : [v])
          .map((x) => (typeof x === "string" ? x : x instanceof Uint8Array ? Buffer.from(x).toString("utf8") : ""))
          .map((x) => {
            if (!x || x.includes("-----BEGIN")) return x;
            try {
              return readFileSync(resolve(x), "utf8");
            } catch {
              return x;
            }
          })
          .filter((x) => x.includes("-----BEGIN"));
        return parts.length ? parts.join("\n") : undefined;
      };
      const key = pem(s.https.key);
      const cert = pem(s.https.cert);
      if (key && cert) out.https = { key, cert };
      else if (s.https.pfx != null) warn("server.https.pfx is not supported; use PEM key and cert");
      else warn("server.https needs PEM key and cert; serving plain http");
    } else if (s.https === true) {
      warn("server.https: true carries no certificate; serving plain http (set key and cert)");
    }
  }
  if (legacy?.skipWebSocketTokenCheck === true) out.skipWebSocketTokenCheck = true;
  if (legacy?.inconsistentCjsInterop === true) out.inconsistentCjsInterop = true;
  return Object.keys(out).length ? out : null;
}
// `preview.*` as resolved by Vite (inheriting `server.*` except the port).
function extractPreview(p) {
  if (!p || typeof p !== "object") return null;
  const out = {};
  if (typeof p.port === "number") out.port = p.port;
  if (typeof p.host === "string") out.host = p.host;
  else if (p.host === true) out.host = "true";
  if (typeof p.strictPort === "boolean") out.strictPort = p.strictPort;
  if (p.open === true || typeof p.open === "string") out.open = p.open;
  const cors = extractCors(p.cors);
  if (cors !== null && cors !== undefined) out.cors = cors;
  const hosts = extractAllowedHosts(p.allowedHosts);
  if (hosts !== null && hosts !== undefined) out.allowedHosts = hosts;
  const headers = stringMap(p.headers);
  if (headers) out.headers = headers;
  if (p.proxy && typeof p.proxy === "object" && Object.keys(p.proxy).length) out.proxy = {};
  return Object.keys(out).length ? out : null;
}
function extractEnvPrefix(p) {
  if (typeof p === "string") return [p];
  if (Array.isArray(p)) return p.filter((x) => typeof x === "string");
  return null;
}
function extractCors(cors) {
  if (typeof cors === "boolean") return cors;
  if (!cors || typeof cors !== "object") return null;
  const out = {};
  const strOrList = (v) =>
    typeof v === "string" ? v : Array.isArray(v) ? v.filter((x) => typeof x === "string") : undefined;
  if (cors.origin === true || cors.origin === false) out.origin = cors.origin;
  else if (strOrList(cors.origin) !== undefined) out.origin = strOrList(cors.origin);
  if (strOrList(cors.methods) !== undefined) out.methods = strOrList(cors.methods);
  if (strOrList(cors.allowedHeaders) !== undefined) out.allowedHeaders = strOrList(cors.allowedHeaders);
  if (typeof cors.credentials === "boolean") out.credentials = cors.credentials;
  if (typeof cors.maxAge === "number") out.maxAge = cors.maxAge;
  return out;
}
function extractAllowedHosts(v) {
  if (v === true) return true;
  if (Array.isArray(v)) return v.filter((x) => typeof x === "string");
  return null;
}

// The `css` block as JSON: preprocessorOptions (additionalData, loadPaths, Less
// and Stylus options), devSourcemap, modules. Function-valued options (an
// `additionalData` callback) cannot cross to Rust and are dropped with a warning.
function extractCss(css) {
  if (!css || typeof css !== "object") return null;
  const po = css.preprocessorOptions;
  if (po && typeof po === "object") {
    for (const [lang, opts] of Object.entries(po)) {
      if (opts && typeof opts.additionalData === "function") {
        warn(`css.preprocessorOptions.${lang}.additionalData is a function; only the string form is applied`);
      }
    }
  }
  if (css.modules && typeof css.modules === "object") {
    for (const k of ["localsConvention", "generateScopedName"]) {
      if (typeof css.modules[k] === "function") warn(`css.modules.${k} is a function; only the string form is applied`);
    }
    if (typeof css.modules.getJSON === "function") warn("css.modules.getJSON is not applied");
  }
  try {
    const out = JSON.parse(JSON.stringify(css));
    // RegExps (globalModulePaths) and functions do not survive JSON; mark them
    // the way rollup options are marked so Rust can read the sources.
    if (css.modules && typeof css.modules === "object") out.modules = markFunctions(css.modules);
    return out && Object.keys(out).length ? out : null;
  } catch {
    return null;
  }
}

// Warns about the options in the USER's config that oj does not apply. Call it
// with the raw config file's export, not the resolved config: Vite's resolveConfig
// fills every option with defaults (esbuild.jsxDev/charset/legalComments, worker,
// ssr.resolve, cors.origin, optimizeDeps.esbuildOptions, terserOptions) and none of
// those are configuration to warn about. `worker` only reaches a build's
// worker bundles, which only an SPA build (`spaBuild`) makes without it.
function warnUnsupported(c, spaBuild = false) {
  if (!c || typeof c !== "object") return;
  if (c.build?.terserOptions) warn("build.terserOptions is not applied (oj minifies with oxc)");
  if (c.esbuild?.jsx === "preserve" || c.oxc?.jsx === "preserve") {
    warn('jsx: "preserve" is not supported; JSX is compiled with the automatic runtime');
  }
  if (c.esbuild && typeof c.esbuild === "object") {
    const rest = Object.keys(c.esbuild).filter((k) => !JSX_ESBUILD_KEYS.includes(k));
    if (rest.length) warn(`esbuild options ${rest.join(", ")} are not applied (jsx* are)`);
  }
  if (c.worker && spaBuild && Object.keys(c.worker).some((k) => !WORKER_KEYS_APPLIED.includes(k))) {
    warn("worker config other than worker.format and worker.rolldownOptions is not applied");
  }
  if (Array.isArray(c.optimizeDeps?.esbuildOptions?.plugins) && c.optimizeDeps.esbuildOptions.plugins.length) {
    warn("optimizeDeps.esbuildOptions.plugins are not applied (scalar esbuild options are)");
  }
  if (Array.isArray(c.optimizeDeps?.rolldownOptions?.plugins) && c.optimizeDeps.rolldownOptions.plugins.length) {
    warn("optimizeDeps.rolldownOptions.plugins are not applied (transform/resolve options are)");
  }
  if (c.optimizeDeps?.rollupOptions) {
    warn("optimizeDeps.rollupOptions is not applied (use rolldownOptions or esbuildOptions)");
  }
  if (typeof c.build?.assetsInlineLimit === "function") {
    warn("build.assetsInlineLimit is a function: dev asks it, a build uses the 4096 byte default");
  }
  if (c.ssr?.resolve && typeof c.ssr.resolve === "object") {
    // ssr.resolve.conditions/externalConditions ARE applied (the preferred
    // source for the Node SSR consumers); the remaining subkeys are inert.
    const inert = Object.keys(c.ssr.resolve).filter((k) => k !== "conditions" && k !== "externalConditions");
    if (inert.length) warn(`ssr.resolve.${inert.join("/")} is not applied (conditions/externalConditions are)`);
  }
  if (c.server?.cors && typeof c.server.cors === "object" && c.server.cors.origin instanceof RegExp) {
    warn("server.cors.origin RegExp is not applied; the localhost default is used");
  }
}

export {
  detectSsrRunnerBacked,
  environmentBuildsBeforeCompat,
  extractAlias,
  extractBuild,
  extractEnvironmentBuild,
  extractWorkerRolldownOptions,
  extractEnvironments,
  extractOptimizeDeps,
  extractProxy,
  extractResolve,
  extractEnvironmentDedupe,
  extractSsr,
  markFunctions,
  mergeConfigLite,
  startRouterOptions,
  warnUnsupported,
};

/// Evaluates the app's vite.config and returns the extracted values. Called by
/// oj through a short-lived JS engine in an `oj engine-job` child process (one
/// isolate and one process per extraction), so a config hook that starts a
/// watcher or an interval dies with the engine, and a native addon the config
/// pulls in (rolldown, under any vite 8 config) registers into a process of
/// its own — re-registering one after a previous engine died can crash the
/// host (napi-rs before 3.10). The RETURN value is the
/// result channel: `__ok: false` marks a config that failed to evaluate (a
/// broken config is not an empty config), `__deps`/`__depsTruncated` feed the
/// extraction cache, and `__stderr` carries everything the run would have
/// printed to stderr.
// How many of the config's own plugins oj's plugin host would run: every one
// outside oj's native and unsupported sets. `apply` is not applied, so this
// can only over-count, which keeps a host. null when the list cannot be read.
async function activePluginCount(raw) {
  if (!raw) return null;
  try {
    return (await flattenPlugins(raw.plugins)).filter(
      (p) => !nativeByName(p, command) && !OJ_UNSUPPORTED_PLUGIN_NAMES.has(p.name),
    ).length;
  } catch {
    return null;
  }
}

// Whether the config carries an editor's HMR gate plugin, which oj replaces
// with its native gate (native-plugins.mjs).
async function hasEditorHmrGate(raw) {
  if (!raw) return false;
  try {
    return (await flattenPlugins(raw.plugins)).some((p) => p?.name === "hmr-gate");
  } catch {
    return false;
  }
}

// Whether the config lists @vitejs/plugin-react (its refresh plugin) or
// @vitejs/plugin-react-swc (whose one transform plugin does the refresh):
// a Start dev bundle on no plugin host wires Fast Refresh itself.
async function hasReactRefresh(raw) {
  if (!raw) return false;
  try {
    return (await flattenPlugins(raw.plugins)).some(
      (p) => p?.name === "vite:react-refresh" || p?.name === "vite:react-swc",
    );
  } catch {
    return false;
  }
}

// What the config's source-tags plugin (native-plugins.mjs) ignores, in a
// development serve (its `apply`): whether a file that uses react-three-fiber
// is left alone, asked by running its transform on such a file (an editor's
// config lists those files in `ignore.files` with a matcher of its own, which
// no option names). lovable-tagger listed (`LOVABLE_TAGGER_PLUGIN`) is not
// asked: it tags at run time, through a ref, and writes no attribute, so the
// attribute oj writes in its stead must leave react-three-fiber alone (R3F
// reads a dashed prop as a nested path). null: no such plugin, or not a
// development serve.
async function sourceTagsOf(raw) {
  if (command !== "serve" || !raw) return null;
  let plugin;
  try {
    const plugins = await flattenPlugins(raw.plugins);
    if (plugins.some((p) => p && p.name === LOVABLE_TAGGER_PLUGIN)) return { ignoreReactThree: true };
    plugin = plugins.find(isSourceTagsPlugin);
  } catch {
    return null;
  }
  if (!plugin) return null;
  try {
    const apply = plugin.apply;
    if (apply === "build") return null;
    if (typeof apply === "function" && !(await apply.call(plugin, { ...raw, mode }, { command, mode }))) return null;
  } catch {
    return null;
  }
  // The probe is a real file beside this script: an editor's matcher reads
  // the file at the id (not the code it is handed) to see what it imports.
  const probePath = resolve(
    dirname(fileURLToPath(import.meta.url)),
    `oj-source-tags-probe-${process.pid}-${Math.random().toString(36).slice(2)}.tsx`,
  );
  let ignoreReactThree = false;
  try {
    writeFileSync(probePath, 'import { Canvas } from "@react-three/fiber";\nexport const Probe = () => <div />;\n');
    const answer = sourceTagsHandler(plugin).call({}, readFileSync(probePath, "utf8"), probePath);
    const code = transformedCode(settled(answer));
    ignoreReactThree = !(typeof code === "string" && code.includes('data-tsd-source="'));
  } catch (error) {
    // A transform that throws on the probe tags nothing: left alone too,
    // and said, as the files it would tag are left alone with it.
    ignoreReactThree = true;
    console.error(
      `oj: source tags: the plugin could not be asked about react-three-fiber (${error && error.message ? error.message : error}); files that use it are left untagged`,
    );
  } finally {
    try {
      unlinkSync(probePath);
    } catch {}
  }
  return { ignoreReactThree };
}

// The option values that cross to Rust: functions (`cssInjectionTarget`, which
// the plugin host asks on its own) and other non-JSON values are dropped.
function jsonOptions(value) {
  try {
    return JSON.parse(JSON.stringify(value, (_, v) => (typeof v === "function" ? undefined : v)));
  } catch {
    return {};
  }
}

// The config's @stylexjs/unplugin, for oj's native StyleX: the options it was
// given, or null when the config has none.
async function stylexPlugin(raw) {
  if (!raw) return null;
  try {
    const plugin = (await flattenPlugins(raw.plugins)).find((p) => p.name === "@stylexjs/unplugin");
    if (!plugin) return null;
    // oj's stand-in for the package (oj_js stand_ins) records them, imported
    // or require()d, from node_modules/@stylexjs/unplugin.
    const options = plugin.__ojStylexOptions;
    if (!options) {
      warn(
        "@stylexjs/unplugin was loaded from outside node_modules/@stylexjs/unplugin, so oj cannot read " +
          "its options and compiles StyleX with the defaults",
      );
      return { options: {} };
    }
    const babel = options.babelConfig;
    if (babel && ((babel.plugins ?? []).length || (babel.presets ?? []).length)) {
      warn("@stylexjs/unplugin babelConfig plugins and presets are not applied (oj compiles StyleX natively)");
    }
    return { options: jsonOptions(options) };
  } catch {
    return null;
  }
}

export async function extract(input) {
  keepForHost = input.keep === true;
  cliInline =
    input.cliInline && typeof input.cliInline === "object" && Object.keys(input.cliInline).length
      ? input.cliInline
      : null;
  keptRun = null;
  globalThis.__ojConfigRun = undefined;
  // The env before the config ran, for the host's diff of what its hooks
  // wrote (getEnvDelta).
  const envBefore = { ...process.env };
  let out;
  capturing = true;
  try {
    out = await extractValues(input);
  } finally {
    capturing = false;
    emitStderr = (text) => process.stderr.write(text);
  }
  if (keptRun && out?.__ok === true) {
    // process.env stays the run's own (its writes, Vite's NODE_ENV): the
    // host serves on it, as Vite's one process does.
    globalThis.__ojConfigRun = { ...keptRun, envBefore };
    out.__kept = { mode: keptRun.mode, command: keptRun.command };
  }
  keptRun = null;
  return out;
}

async function extractValues(input) {
  configPath = String(input.vite);
  appRoot = String(input.root);
  command = input.command || "serve";
  mode = input.mode || "development";
  modeExplicit = input.modeKind !== "default";
  ojCacheDir = typeof input.cacheDir === "string" && input.cacheDir ? input.cacheDir : null;
  const chunks = [];
  installOutputCapture(chunks);
  observedEnvReads.clear();
  observedEnvProbed.clear();
  configBundles.clear();
  observedEnvListed = false;
  observedEnvEnumerated = false;
  observedEnvCopied = false;
  listingCopied = false;
  listingByConfig = null;
  listingIsConfigs = false;
  sweptKeys.clear();
  sweepKey = null;
  walkSweeping = true;
  listedKeys = null;
  isolateProcessForExtraction();
  defaultNodeEnv = command === "build" ? "production" : "development";
  nodeEnvWasSet = !!process.env.NODE_ENV;
  if (!nodeEnvWasSet) process.env.NODE_ENV = defaultNodeEnv;
  appRequire = createRequire(pathToFileURL(appRoot + "/package.json").href);
  directDeps = [];
  try {
    const pkg = JSON.parse(readFileSync(appRoot + "/package.json", "utf8"));
    directDeps = Object.keys({ ...pkg.dependencies, ...pkg.devDependencies });
  } catch {}
  observedConfigReads.clear();
  observedReadsTruncated = false;
  try {
    installConfigReadRecorder();
    const restoreGenerator = await recordStartRouterPaths();
    let importProtection;
    let loaded;
    try {
      importProtection = await recordStartImportProtection(appRoot);
      loaded = await loadConfig();
    } finally {
      restoreGenerator();
      importProtection?.restore();
    }
    const startImportProtection = importProtection.read();
    const { config, raw, deps, runnerBacked, merge } = loaded ?? {};
    const c = config ?? {};
    warnUnsupported(raw ?? c, input.spaBuild === true);
    // Extraction is the single runner-backed detection authority (the plugin
    // host and every Rust consumer read what it publishes). On the resolveConfig
    // path the sentinel decided inside Vite's own hook run; otherwise the port
    // runs the RAW config's fresh plugin instances (no resolved-config hooks ran
    // in this process then). Vite's mode rule (config.ts): an explicit inline
    // mode wins, else the config file's own. isSsrBuild: Vite computes it from
    // the INLINE config BEFORE the file loads (`config = inlineConfig`;
    // `isSsrBuild: command === "build" && !!config.build?.ssr`) and never
    // recomputes it, so a build.ssr that only the config FILE sets is invisible
    // to config hooks under Vite too; the command line's `--ssr` is the one
    // inline build.ssr, so it is true for a build with that flag alone.
    const ssrRunnerBacked =
      typeof runnerBacked === "boolean"
        ? runnerBacked
        : await detectSsrRunnerBacked(
            raw,
            {
              command,
              mode: modeExplicit ? mode : typeof raw?.mode === "string" ? raw.mode : mode,
              isSsrBuild: inlineSsrBuild(),
            },
            merge ?? mergeConfigLite,
          );
    // The values, read off a resolved config: this one, and on the host's
    // engine again once the host ran the configResolved hooks on it (Vite
    // runs them inside resolveConfig, on the config it then serves from).
    // The environments' build options as they resolved before config.ts's
    // ssrEmitAssets back-compat (a symbol property of this resolve): the
    // host's plain copy of the config carries no symbol, so the values read
    // off that copy take this resolve's.
    const ownEnvironmentBuilds = c?.[ENVIRONMENT_BUILDS];
    const valuesOf = async (c, { quiet = false } = {}) => {
      quietWarnings = quiet;
      try {
        const values = await readValues(c);
        // After the values: what reading them warned is in the transcript.
        return { ...values, __stderr: chunks.join("") };
      } finally {
        quietWarnings = false;
      }
    };
    const readValues = async (c) => {
      let ssr = extractSsr(c.ssr, c.environments?.ssr);
      let resolveOut = extractResolve(c.resolve);
      if (raw == null) {
        // No raw config means detection could not run: the resolved ssr.resolve
        // conditions may describe a plugin's foreign runtime (workerd) that Node
        // consumers must never adopt undetected. Correctness over completeness:
        // withhold the sugar (loadConfig already warned) and let defaults stand.
        if (ssr) {
          delete ssr.resolve;
          if (Object.keys(ssr).length === 0) ssr = null;
        }
        // Same rule for the resolved TOP-LEVEL conditions: that list is Vite's
        // client-environment fill (browser-bearing, possibly plugin-extended) and
        // the Node consumers would adopt it with no detection to gate it — no
        // foreign conditions may reach them undetected on this path either.
        if (resolveOut) {
          delete resolveOut.conditions;
          delete resolveOut.externalConditions;
          if (Object.keys(resolveOut).length === 0) resolveOut = null;
        }
      }
      // How the app applies tsconfig `paths`: vite-tsconfig-paths in the plugin
      // list, Vite 8's own `resolve.tsconfigPaths`, or neither (no paths).
      // Vite's top-level `tsconfig` option names the one file its own
      // resolver reads. The plugin names are the ones Vite's own warning
      // recognizes (resolveConfig).
      const tsconfigPathsPlugin = (c.plugins ?? []).some(
        (p) => p?.name === "vite-tsconfig-paths" || p?.name === "vite-plugin-tsconfig-paths",
      );
      resolveOut = {
        ...(resolveOut ?? {}),
        tsconfigPaths: c.resolve?.tsconfigPaths === true,
        tsconfigPathsPlugin,
        tsconfigFile: typeof c.tsconfig === "string" ? c.tsconfig : null,
      };
      recordEnvFilesForMode(
        typeof c.mode === "string" ? c.mode : mode,
        c.envDir === false || c.envFile === false ? false : typeof c.envDir === "string" ? c.envDir : null,
      );
      closeListing();
      const envPrefixes = (Array.isArray(c.envPrefix) ? c.envPrefix : [c.envPrefix ?? "VITE_"]).filter(
        (p) => typeof p === "string",
      );
      return {
        __ok: true,
        // Config imports plus the config-shaped files (.json/.jsonc/.toml,
        // .env*) the evaluation read (or probed): both invalidate the
        // extraction cache when they change.
        __deps: [...new Set([...(deps ?? []), ...observedConfigReads])],
        // The recorder overflowed: __deps is incomplete, so the caller must
        // not cache this extraction under it (absent when the stamp is whole).
        ...(observedReadsTruncated ? { __depsTruncated: true } : {}),
        // The env the evaluation read by name (see recordingEnv; a copy's
        // sweep is __envEnumerated instead): the Rust cache stamps these
        // values, so another value is a miss as Vite re-reads them.
        __envReads: [...observedEnvReads].sort(),
        // The env the evaluation wrote (the config's own top level and the
        // plugins' config() hooks): the server's import.meta.env carries a
        // prefixed one as Vite's does, for what compiles before the plugin
        // host reports its own delta.
        __envDelta: envDelta(envPrefixes),
        __envProbed: [...observedEnvProbed].sort(),
        __envListed: observedEnvListed,
        __envEnumerated: observedEnvEnumerated || observedEnvCopied,
        __envPrefixes: envPrefixes,
        base: typeof c.base === "string" ? c.base : null,
        publicDir: typeof c.publicDir === "string" ? c.publicDir : c.publicDir === false ? false : null,
        cacheDir: typeof c.cacheDir === "string" ? c.cacheDir : null,
        port: typeof c.server?.port === "number" ? c.server.port : null,
        origin: typeof c.server?.origin === "string" ? c.server.origin : null,
        host: typeof c.server?.host === "string" ? c.server.host : null,
        hmr: c.server?.hmr === false ? false : null,
        fsAllow: Array.isArray(c.server?.fs?.allow) ? c.server.fs.allow.filter((x) => typeof x === "string") : null,
        fsStrict: typeof c.server?.fs?.strict === "boolean" ? c.server.fs.strict : null,
        // The RESOLVED `server.watch.ignored`: plugin config hooks add entries
        // (vite-plugin-cloudflare ignores `**/.wrangler/**`) that exist nowhere
        // in the user's own config. String globs only; RegExp and function
        // matchers cannot cross the bridge (same rule as oj's WatchConfig).
        watchIgnored: extractWatchIgnored(c.server?.watch?.ignored),
        define: extractDefine(c.define),
        alias: extractAlias(c.resolve?.alias),
        headers: stringMap(c.server?.headers),
        proxy: extractProxy(c.server?.proxy),
        rollupOptions: markFunctions(c.build?.rolldownOptions ?? c.build?.rollupOptions ?? null),
        // Vite 8's top-level `input`: the build's entries when
        // `rolldownOptions.input` names none (build.ts), every environment's
        // own `input` filled from it (config.ts).
        input: c.input == null ? null : markFunctions(c.input),
        environments: extractEnvironments(c.environments, c[ENVIRONMENT_BUILDS] ?? ownEnvironmentBuilds),
        assetsInlineLimit: typeof c.build?.assetsInlineLimit === "number" ? c.build.assetsInlineLimit : null,
        // The function itself stays in the plugin host, which dev asks per file.
        assetsInlineLimitFn: typeof c.build?.assetsInlineLimit === "function" ? true : null,
        // `experimental.renderBuiltUrl` stays in the plugin host too, which
        // a build asks for each output file's URL.
        experimental: typeof c.experimental?.renderBuiltUrl === "function" ? { renderBuiltUrlFn: true } : null,
        // Each environment's own resolved value: a number, or "fn" for a function.
        assetsInlineLimitEnvs: Object.fromEntries(
          Object.entries(c.environments ?? {}).flatMap(([name, env]) => {
            const limit = env?.build?.assetsInlineLimit;
            if (typeof limit === "number") return [[name, limit]];
            return typeof limit === "function" ? [[name, "fn"]] : [];
          }),
        ),
        dedupe: Array.isArray(c.resolve?.dedupe) ? c.resolve.dedupe.filter((x) => typeof x === "string") : null,
        // Each environment's own resolved list: oj's top-level list can differ
        // from Vite's (the config file's wins), so nothing is subtracted here.
        clientDedupe: extractEnvironmentDedupe(c, "client"),
        ssrDedupe: extractEnvironmentDedupe(c, "ssr"),
        optimizeDeps: extractOptimizeDeps(c.optimizeDeps, raw?.optimizeDeps),
        build: extractBuild(c.build),
        // `worker.format`: "iife" (Vite's default) or "es", which decides how a
        // build's worker bundles are wrapped and started.
        workerFormat: typeof c.worker?.format === "string" ? c.worker.format : null,
        // `worker.rolldownOptions` (`rollupOptions` before it): spread into a
        // worker's own bundle and generate call by Vite's worker plugin.
        workerRolldownOptions: extractWorkerRolldownOptions(c.worker),
        oxc: extractOxc(c.oxc),
        esbuild: extractEsbuild(c.esbuild),
        json: extractJson(c.json),
        ssr: ssrRunnerBacked ? { ...(ssr ?? {}), runnerBacked: true } : ssr,
        mode: typeof c.mode === "string" ? c.mode : null,
        resolve: resolveOut,
        // The RAW config file's own top-level `resolve` block. The resolved
        // config's `resolve.conditions` is Vite's CLIENT environment list
        // (browser-bearing defaults) — never a server-side conditions source —
        // while this one is user-authored and runtime-neutral: the Node SSR
        // consumers add it to their Node defaults when ssr is runner-backed.
        rawResolve: extractResolve(raw?.resolve),
        serverFlags: extractServerFlags(c.server, c.legacy, c.appType),
        css: extractCss(c.css),
        envPrefix: extractEnvPrefix(c.envPrefix),
        // `envDir: false` loads no .env file at all (env.ts getEnvFilesForMode
        // returns []); it travels as `false`.
        envDir: c.envDir === false || c.envFile === false ? false : typeof c.envDir === "string" ? c.envDir : null,
        // Only when Start's generator ran: a plain app's output stays the one
        // the Rust static reader's template holds (static_config_parity).
        ...(startRouterPaths ? { startRouter: startRouterPaths } : {}),
        ...(startImportProtection ? { startImportProtection } : {}),
        cors: extractCors(c.server?.cors),
        allowedHosts: extractAllowedHosts(c.server?.allowedHosts),
        preview: extractPreview(c.preview),
        appType: typeof c.appType === "string" ? c.appType : null,
        html: typeof c.html?.cspNonce === "string" ? { cspNonce: c.html.cspNonce } : null,
        assetsInclude: extractAssetsInclude(raw?.assetsInclude),
        activePlugins: await activePluginCount(raw),
        resolveError: resolveFailure ? String((resolveFailure && resolveFailure.message) || resolveFailure) : null,
        stylex: await stylexPlugin(raw),
        editorHmrGate: await hasEditorHmrGate(raw),
        sourceTags: await sourceTagsOf(raw),
        reactRefresh: await hasReactRefresh(raw),
      };
    };
    const out = await valuesOf(c);
    if (keptRun) keptRun.valuesOf = valuesOf;
    return out;
  } catch (e) {
    emitStderr(`oj: could not extract vite.config values: ${(e && e.stack) || e}\n`);
    // A config that failed to evaluate is not a config with no values: __ok
    // stays false and the caller refuses to serve defaults under it.
    return { __ok: false, __stderr: chunks.join("") };
  }
}
