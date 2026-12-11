<!-- LOGO -->
<h1>
<p align="center">
  <img src="/assets/OJ-spill.png" alt="OJ logo" width="256">
  <br>OJ
</p>
</h1>

Experimental next generation frontend tooling.

It optimizes for memory and cold start, where running many builds (CI, agents, multi-tenant) under Vite gets expensive. OJ is meant to run real production React apps without changes to their source.

## Server rendering

There is an SSR mode: `oj dev --ssr src/entry-server.tsx` in dev, and `oj build --ssr` for production. It streams the HTML out with `renderToReadableStream` instead of buffering, and the client hydrates through
the normal dev pipeline, so Fast Refresh and HMR keep working over a server-rendered page.

In dev the server modules run in a small persistent Node process (a module runner using `vm.SourceTextModule`) that re-evaluates only what changed, instead of rebuilding a bundle per request.

## Plugins

Vite/Rollup-style plugins run through a persistent Node plugin host. Drop an `oj.plugins.mjs` at the app root that default-exports a plugin array, or let oj read an app's `vite.config.{ts,js,mjs}` and pick up its `plugins` array directly.

A TypeScript config (including one that imports local `.ts` files) is loaded via Vite's own config loader when Vite is installed, or bundled with the app's esbuild otherwise. From a `vite.config` oj also adopts the app's `base`, `server.port`/`host`, `define`, and `resolve.alias` for any field its own config
leaves unset, alias entries resolve alongside tsconfig `paths`, in both `oj dev` and `oj build`.

## Engineless dev server

`oj dev` boots a plain React app with no JavaScript engine at all. Vite resolves a config by evaluating it; oj reads it in Rust instead when it is in the literal shape such a config takes (an object, or a function of `{ mode, command }` returning one, with `react()`, a plugin behind a guard on `mode` or `command`, `.filter(Boolean)`, `server.port`, `host` and `hmr.overlay`, `resolve.alias` and `dedupe`) and the installed Vite, plugin-react and lovable-tagger are versions a parity test has proved: the read fills the same result the evaluation would, checked equal on every accepted shape (`crates/oj/tests/static_config_parity.rs`). Every plugin such a config lists is one oj runs natively (`@vitejs/plugin-react`'s refresh, `lovable-tagger`'s and TanStack Devtools' source tags, an HMR gate, `@stylexjs/unplugin`), so no plugin host starts either. Anything beside that shape, or another toolchain version, goes to the engine as before: the reader is a shortcut with the same output, never a different answer. `DEBUG=oj:boot` prints `vite-extract static (no engine)` on such a boot, and why it declined otherwise.

Measured on a plain React + Tailwind 3 app (vite 8.3.8, plugin-react 6.0.5, lovable-tagger 1.3.4), release builds, five boots each, medians, on a 56-core Linux box. A cold boot has every cache removed before it (`.oj-cache` and `node_modules/.vite`); a warm boot keeps `.oj-cache` from a boot before, with the compiled stylesheet in it (the next section). Time from spawn to the first 200 on `/` and on a module; RSS and threads a second after the eager module graph is ready.

| oj | boot | config | first `/` | first module | RSS | threads | JS engine |
|---|---|---|---|---|---|---|---|
| **after 0.5.12, engineless** | **warm** | **read in Rust** | **38 ms** | **55 ms** | **42 MB** | **110** | **none at all** |
| after 0.5.12, engineless | cold | read in Rust | 40 ms | 57 ms | 233 MB | 201 | compiles the stylesheet |
| 0.5.12, engineless | cold | read in Rust | 76 ms | 92 ms | 231 MB | 204 | compiles the stylesheet |
| 0.5.12, the same app with one env read in its config | cold | evaluated | 622 ms | 638 ms | 264 MB | 260 | evaluates the config, compiles the stylesheet |
| 0.5.11 | cold | evaluated | 725 ms | 741 ms | 331 MB | 313 | evaluates the config, hosts the tagger, compiles the stylesheet |

On a cold boot the six engine threads left are Tailwind 3's CSS pipeline (PostCSS runs on the embedded engine, spawned on the first stylesheet), and the stylesheet itself serves some 850 ms after spawn. A warm boot serves it from the cache 57 ms after spawn and starts no engine: no V8 thread in the process, the whole module graph ready 64 ms after spawn. The 36 ms between the two cold rows is the boot's own waste, removed after 0.5.12 (the changelog's Unreleased entry).

## Source tags

`oj dev --source-tags` gives every JSX element of an app module a `data-tsd-source="file:line:col"` attribute, the attribute TanStack Devtools' Vite plugin (`@tanstack/devtools-vite`, `injectSource`) writes, so an editor or a devtools panel can map a rendered element back to its source. A development-mode config that carries that plugin gets the same without the flag, and the plugin host leaves the plugin out: oj tags on the AST its compile parses anyway, or in the module's text ahead of a transform that must see the tagged source, in the dev server, the SSR pipeline and a TanStack Start app's client bundle alike. The plugin's rules hold (only JSX inside a function, never a Fragment or an element that spreads the enclosing function's props, the file from the root with a leading slash, 1-based line and UTF-16 column, nothing under `node_modules`, `dist` or `build`); a source file a plugin loads is tagged, a virtual module or a generated component (an svg's, an MDX page's) is not; whether the plugin leaves files that use react-three-fiber alone is asked of the instance, its other `ignore` patterns are not read. oj itself tags nothing in a build.

## Compiled sheets across starts

`oj dev` keeps each compiled Tailwind/PostCSS sheet under `.oj-cache/v1/css-sheets` (or `OJ_CACHE_DIR`) and serves it without starting the CSS engine while the sheet's text, the files its compile read (the Tailwind config and its imports, the content the globs name, file by file), the PostCSS config, the lockfiles, the toolchain's package.json files and the mode are unchanged; any of those changing, or another oj version, compiles again. On a plain Tailwind 3 app that takes some 850 ms off the second boot, which then starts no CSS engine (and, when its config needs none either, no JavaScript engine at all). `DEBUG=oj:boot` prints `tailwind sheet <url> from cache (no engine)`, `compiled (engine)` or `cache miss: <why>`; delete the directory to clear it.

## Runtime env

Normally an `import.meta.env` value is baked into the compiled code, so changing it means restarting the dev server. A runtime env key is read when the page loads instead. That helps when the dev server starts before its backend does (a preview whose database comes up later), or when it gets pointed at another backend while it runs.

```sh
OJ_RUNTIME_ENV_KEYS=VITE_API_URL,VITE_API_KEY oj dev
```

`OJ_RUNTIME_ENV_KEYS` lists the keys, separated by commas. The list is fixed when the server starts. Until a key is given a value, it reads what `.env` has for it, as it would without this.

Set the values over HTTP, from the same machine:

```sh
curl -X POST http://localhost:<port>/@oj/env -d '{"VITE_API_URL": "/_port_8001"}'   # null unsets a key
curl http://localhost:<port>/@oj/env                                                # each key, its value and where it came from
```

When a value changes, open pages reload and pick it up. Nothing is recompiled. `%KEY%` in index.html follows the values too.

A value set this way wins over the `.env` literal. Set values survive a restart of the dev server (a config or `.env` edit).

The endpoint only answers a direct caller on the same machine. A request from another machine, from a browser or through a proxy is refused.

A script that waits for every key to be set can ask `GET /@oj/env`: it answers `"state": "bound"` once they all are.

Good to know:

- The values set over HTTP are limited to 64 KB together.
- Under the hood, a module that reads a key compiles to `globalThis.__oj_env.KEY` and imports `/@oj/env.js`, which the server renders on each request. Workers are covered too.
- This is for plain `oj dev` only, for now. `oj dev --ssr` and TanStack Start apps print a warning and keep the baked values. `oj build` always bakes them.

## TanStack Start

Point oj at a TanStack Start app and it runs the framework directly, no source changes. It detects Start from the app itself:

```sh
oj dev web                                       # dev server for the ./web Start app
oj build web                                     # production build
```

Dev serves file-based routes with streaming SSR and client hydration, keeps Fast Refresh working, runs server functions in the module runner, and applies the app's `vite.config` plugins (React and the app's own). `oj build` emits a Node `server.mjs`, a Cloudflare `worker.mjs` (`nodejs_compat`), content-hashed client assets, and prerendered routes. oj's own docs site (`www/`) is a TanStack Start app built by oj and served from a Cloudflare Worker.

In dev, `GET /@oj/tanstack/routes.json` returns the app's routes as JSON, so a tool next to the page (a route picker in a preview, say) can list them. oj reads the generated route tree (`routeTree.gen.ts`) on every request, so a route you add or remove shows up right away.

```json
{
  "routes": [
    { "path": "/", "id": "/", "file": "src/routes/index.tsx" },
    { "path": "/dash", "id": "/_layout/dash", "file": "src/routes/_layout/dash.tsx" },
    { "path": "/files/$", "id": "/files/$", "file": "src/routes/files.$.tsx", "params": ["_splat"] },
    { "path": "/posts/$postId", "id": "/posts/$postId", "file": "src/routes/posts.$postId.tsx", "params": ["postId"] }
  ]
}
```

- `path`: what the router matches, and what a picker navigates to.
- `id`: the route id. It differs from `path` under a pathless layout or a route group.
- `file`: the route's source file, relative to the app root.
- `params`: the dynamic parts of `path`, in order (`_splat` for a `$` splat). Left out when there are none.

Pathless layouts and the root aren't listed, since you can't navigate to them. An app whose routes are written in code instead of files gets an empty list.

## Type checking

`oj typecheck` is `tsc` on [tsrs](https://github.com/oxc-project/tsrs) (the Rust port of the TypeScript 7 compiler, built into oj). It takes the arguments `tsc` (tsgo) takes and prints and exits as TypeScript 7.0's does, so a build that calls tsgo can call `oj typecheck` in its place. The lib files are TypeScript 7.1's (default target ES2026), listed as `bundled:///libs/...`.

`oj dev --typecheck` keeps a checker warm beside the dev server, and `oj dev-typecheck` asks it. It checks the way `tsc -b --noEmit` does, prints tsc's `file(line,col): error TSn: message` lines and exits 0 when clean, 2 on type errors and 1 when it cannot check.

```sh
oj typecheck -p web/tsconfig.json --noEmit       # tsc's own command line, output and exit codes
oj dev web --typecheck                           # dev server that keeps a checker warm for ./web
oj dev-typecheck web                             # asks that server
oj dev-typecheck web --changed src/App.tsx       # names a file just written, so the answer covers it
oj dev-typecheck web --json                      # the report as JSON
```

How the warm checker works:

- `oj dev --typecheck` starts a checker in a child `oj` process beside the dev server, so a crash or hang in it never takes the server down; the next check starts a new one. It opens the projects `tsc -b` would build from the root `tsconfig.json` once the server has served its first page and been quiet for a second (sooner when a check is requested), so it never competes with that page, and the dev server's watcher forwards every change to it. Once changes settle it checks again, so a request usually finds a current report.
- Every dev server writes its address (app root, pid, host, port and whether it runs `--typecheck`) to `.oj-cache/v1/dev-server.json`; apps that share an `OJ_CACHE_DIR` share the file, and a server without `--typecheck` leaves a live `--typecheck` server's entry in place. `oj dev-typecheck <dir>` reads it and posts to the server's `/@oj/typecheck`, which answers only local callers (not browsers or the preview proxy). Files named with `--changed` are re-read before the answer, so it never waits on the watcher. It does not check on its own: with no dev server running for that root it says `no dev server found`, with one started without `--typecheck` it says `dev server was started without --typecheck`, and it cannot reach a server that runs over https; all exit 1. With no root named it asks about the root `oj dev` would serve.
- After an edit, only the files it affects are checked again, as `tsc --watch` does: each project keeps an incremental program whose per-file results carry over to the next one. An edit that leaves a file's exported types unchanged re-checks only that file. An edit that changes them also re-checks every file that imports it, directly or not, which can be most of an app for a widely shared module.
- That needs each file's declaration signature, which the checker records in the background once it has heard nothing (no change, no check) for a second after a check; a burst of edits records once, after it. A check that arrives while it records stops it before the next file. It leaves out the files whose declaration emit is slow: the TanStack Router route tree (`tsr.config.json`'s `generatedRouteTree`, `src/routeTree.gen.ts` by default), whose one declaration types every route, and any file it once took a second or more to emit. A change to one of those re-checks the files that import it.
- An edit to a tsconfig, `package.json` or a lockfile opens the projects again from scratch.


## Running a snippet in the pages from beside the server

`oj dev --viewer-bridge` serves `POST /__oj/execute` to a tool on the same machine as the dev server (an agent's CLI, a test runner): `{"code", "timeout_ms"}` runs `code` as an async function body in every page whose dev client is connected and answers `{"request_id", "viewer_count", "responded_count", "left_count", "timed_out_count", "results": [{"viewer_id", "ok", "value" | "error", "duration_ms"}]}` once each page has answered or left or the timeout (1500 ms unsaid, at most 5000) is up (a wait for reloading pages, below, has the same budget again before it) (`left_count`: asked, then gone before answering; `timed_out_count`: still there and silent); a value goes back as JSON (a BigInt as its digits, a cycle as `"[Circular]"`, an Error as its name, message and stack); a page on a TanStack Start document answers through Start's own socket (a document a worker environment renders, a Cloudflare app's, through the dev client's own; Start's dials with `hmr=page` and is not a viewer); a value over 512 KiB as JSON comes back as a `TooLarge` failure. The server counts the pages itself and knows when it told them to reload (a flush of the full-reload gate, a full-reload for every page or for the SPA shell), so a snippet sent on the heels of a reload waits, up to the timeout, for the pages to be back before it goes out, instead of landing on one mid-unload; any new connection counts as a page back, and a page not back within ten seconds was closed, and is waited for no longer. How many pages are connected rides the gate status: `GET /__hmr_gate` answers `viewerCount` under the flag, for a tool that asks before it runs anything, and `connectionSeq`, the pages connected so far (a page that reloads leaves the count and moves the sequence), withheld from a cross-origin page and from a proxy as the other local endpoints are. A page is a viewer; a tool on Vite's client channel (a `vite-hmr` dial at the root), a client offering `oj-hmr` on a Start page socket (a readiness probe) and a worker running the dev client (it dials with `scope=worker`) are not, since none answers. Execute runs code in every open page, so it is a control surface: without the flag it is 404, a browser's request (it carries `Origin`) or one through a proxy (`X-Forwarded-Host`) is refused, and so is a connection from another machine or one a local proxy relays.

`oj dev --forward-console-log=<path>` appends every `server.forwardConsole` event the pages send (uncaught errors, unhandled rejections and the forwarded console levels: a config's `server.forwardConsole.logLevels`, else `error` and `warn`, so `console.log` is not in the file unless the config names `log`) to that file as one JSON line each, `{"type", "data", "receivedAt", "viewerId"}` (the page's connection as the bridge numbers it; absent for a worker) with the payload as the page sent it and the epoch milliseconds it arrived, for a supervisor that reads the browser's errors back after the fact. The file is created empty at boot (its directory with it; a restart on a config or env change is a boot too), so it holds this server's events; an event past 256 KiB is replaced by a line that says so. The flag takes its path with `=`; the bare flag writes to the file `OJ_FORWARD_CONSOLE_FILE` names, so a supervisor can fix the path in the environment and turn the log on per run; the variable on its own turns nothing on, and the flag's own path beats it. The flag turns forwarding on, over the config and `OJ_FORWARD_CONSOLE` alike (a config read from Vite carries Vite's own default for the setting, which cannot be told from one the app made), keeping the console levels a config names.

## Linting

`oj lint` is the project's [oxlint](https://oxc.rs/docs/guide/usage/linter) with oj as the backend for its type-aware rules (`typescript/no-floating-promises`, `typescript/no-misused-promises` and the rest of tsgolint's). oxlint lints syntax itself and hands the rules that need types to a backend process, tsgolint by default; oj carries [tsrs](https://github.com/oxc-project/tsrs)'s port of those rules, on the checker `oj typecheck` runs. It takes the arguments oxlint takes, reads the project's oxlint config, and prints and exits as oxlint does.

```sh
oj lint                    # oxlint --type-aware, on oj's checker
oj lint --fix src          # oxlint's own flags pass through
```

oxlint comes from the project (`node_modules/.bin/oxlint`, from the current directory up; `OJ_OXLINT_PATH` names another). A project that runs oxlint itself can point it at oj instead: `OXLINT_TSGOLINT_PATH=$(which oj) oxlint --type-aware`.

## Quickstart

Install the CLI from crates.io, then run `oj` in any app:

```sh
cargo install oj --locked                       # install the `oj` CLI
oj dev                                           # dev server for the current app on :5199
oj build                                         # production build into ./dist
```

Or with [Homebrew](https://formulae.brew.sh/formula/lovable-oj):

```sh
brew install lovable-oj
```

Or with Nix:

```sh
nix run github:lovablelabs/oj -- dev
```

### Supported targets

oj embeds V8, so it builds on the targets rusty_v8 ships prebuilt static
libs for: Linux glibc x64/arm64, Linux musl x64/arm64, macOS x64/arm64, and
Windows MSVC x64/arm64.

## Benchmarks

Generated fanout-10 React component trees, measured save-to-paint with Playwright against Vite 8.3.5 (Rolldown-based) on an Apple M5 Max, in both its default dev mode (vite) and its experimental bundled dev mode (vite-fbm). p50/p95 over 5 cold+warm restart cycles and 10 HMR edits. Measured with oj 0.2.46.

Memory is measured over the whole process tree, and reported two ways: resident set (tree RSS) and macOS physical footprint, which excludes clean and reclaimable resident pages and so bounds retained memory. Forced-GC RSS is not a column because it cannot be measured symmetrically (Node exposes an external GC handle through its inspector; embedded V8 does not) — for reference, forcing GC before measuring lowered vite's tree RSS by roughly a third in our runs, still well above its footprint. Methodology corrections owe to [#202](https://github.com/lovablelabs/oj/issues/202).

**1,000 components (p50/p95):**

| tool | cold start | warm start | reload | HMR | tree RSS | footprint |
|---|---|---|---|---|---|---|
| **oj** | **466/558ms** | **321/327ms** | **166/168ms** | **57/59ms** | **180MB** | **136MB** |
| vite | 641/648ms | 600/606ms | 167/167ms | 38/76ms | 398MB | 338MB |
| vite-fbm | 317/356ms | 317/323ms | 47/48ms | 56/59ms | 357MB | 306MB |

**5,000 components (p50/p95):**

| tool | cold start | warm start | reload | HMR | tree RSS | footprint |
|---|---|---|---|---|---|---|
| **oj** | **1280/1451ms** | **1024/1038ms** | **722/726ms** | **61/62ms** | **398MB** | **146MB** |
| vite | 2312/2321ms | 2133/2153ms | 710/713ms | 156/158ms | 848MB | 731MB |
| vite-fbm | 989/995ms | 998/1000ms | 177/179ms | 60/67ms | 978MB | 931MB |

**10,000 components (p50/p95):**

| tool | cold start | warm start | reload | HMR | tree RSS | footprint |
|---|---|---|---|---|---|---|
| **oj** | **2380/2395ms** | **1929/1942ms** | **1431/1452ms** | **66/175ms** | **684MB** | **201MB** |
| vite | 4554/4559ms | 4163/4185ms | 1383/1407ms | 152/157ms | 1414MB | 1331MB |
| vite-fbm | 1379/1381ms | 1373/1378ms | 266/273ms | 67/72ms | 1740MB | 1741MB |

Against Vite's default dev, oj starts faster at every size: cold 1.4x at 1k to 1.9x at 10k, warm 1.9x to 2.2x. Reload is level with it. Vite's experimental bundled dev starts faster than oj and reloads far faster, because it serves one bundle instead of thousands of modules. HMR matches bundled dev at every size, and beats default dev from 5k up (default dev is faster at 1k). Memory is oj's largest and most consistent win: a 136-201MB footprint against Vite's 306MB-1.7GB, from 2.5x less than default dev at 1k to 6.6x less at 10k, measured over whole process trees.

Production builds (`oj build` vs `vite build`) produce the same output on the 10,000-component app. `oj build` is currently slower there: 697ms against Vite's 476ms with oj's cache cleared before each build, 523ms against 479ms primed (median of 7 interleaved runs).

## Reference reading

- [oxc_transformer/examples/transformer.rs](https://github.com/oxc-project/oxc/blob/main/crates/oxc_transformer/examples/transformer.rs): the pipeline oj's compiler is based on
- [oxc_transformer/src/jsx](https://github.com/oxc-project/oxc/tree/main/crates/oxc_transformer/src/jsx): JSX + ReactRefresh transform internals
- [vitejs/vite-plugin-react](https://github.com/vitejs/vite-plugin-react): the Fast Refresh glue semantics oj replicates
- [vite/packages/vite/src/node/server](https://github.com/vitejs/vite/tree/main/packages/vite/src/node/server): HMR propagation, `import.meta.hot` protocol
- [rolldown/rolldown](https://github.com/rolldown/rolldown): plugin hook filters, the prod linker oj embeds

## Misc

```sh
cargo run -p oj -- dev playground                 # dev server for ./playground on :5199
cargo run -p oj -- dev playground --ssr src/entry-server.tsx # streaming SSR + hydration
cargo run -p oj -- build playground               # production build into playground/dist
make test                                         # rust unit + integration tests (nextest, in parallel)
node --test e2e/unit/*.test.mjs                   # js unit tests (adapter helpers)
node e2e/run.mjs                                  # browser e2e suite
node e2e/ssr-dev.mjs                              # SSR dev e2e, e2e/ssr-prod.mjs for the built server
cargo test -p oj --test start                     # tanstack start integration (see e2e/fixtures/start-app)
node e2e/dep-optimize.mjs                         # dependency pre-bundle + cjs interop integration
cargo test -p oj --bin oj plugin_api_tests       # build plugin API, rollupOptions, ssr, css and assetsDir options (in-process)
cargo test -p oj_server --test dev                # dev server config, css, plugin hooks, ws and HMR sockets (in-process)
node e2e/config-proxy.mjs                         # adopt vite.config server.proxy + ignored-config warnings
node e2e/proxy-regex-context.mjs                  # server.proxy "^..." regex contexts (path + query), like Vite
node e2e/hmr-overlay-recovery.mjs                 # startup compile error: buffered overlay, reload on first update
node e2e/hmr-json-update.mjs                      # editing an imported .json hot-updates its boundary (?t= stamp)
node e2e/hmr-unresolved-import.mjs                # missing ./import fails with an overlay; creating the file recovers
node e2e/host-binding.mjs                         # dev/preview --host + server.host bind all interfaces
node e2e/awkward-paths.mjs                         # percent-encoded filenames served, traversal contained
node bench/generate.mjs 1000                      # generate a benchmark app (then npm i inside it)
node bench/run.mjs 1000                           # p50/p95 benchmark vs vite
node bench/card.mjs                               # render bench/card.html to oj-benchmarks.png
```

## Testing

```sh
make test                                         # unit + integration suites
node e2e/run.mjs                                  # the end-to-end suite
```

The suite is organized by failure mode rather than by module ~ adversarial
input, boundary shapes, contention, injected faults, and properties that hold
for every input ~ and `docs/development/testing.md` describes the layers, the
fuzz targets, and the behaviours that are deliberate boundaries rather than
gaps.


## License

MIT, see [LICENSE](LICENSE).

OJ was created by [Raphael Amorim](https://rapha.land/introducing-oj/) and has since migrated to [Lovable](https://lovable.dev), which now maintains the project.