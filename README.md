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


## Linting

`oj lint` is the project's [oxlint](https://oxc.rs/docs/guide/usage/linter) with oj as the backend for its type-aware rules (`typescript/no-floating-promises`, `typescript/no-misused-promises` and the rest of tsgolint's). oxlint lints syntax itself and hands the rules that need types to a backend process, tsgolint by default; oj carries [tsrs](https://github.com/oxc-project/tsrs)'s port of those rules, on the checker `oj typecheck` runs. It takes the arguments oxlint takes, reads the project's oxlint config, and prints and exits as oxlint does.

```sh
oj lint                    # oxlint --type-aware, on oj's checker
oj lint --fix src          # oxlint's own flags pass through
```

oxlint comes from the project (`node_modules/.bin/oxlint`, from the current directory up; `OJ_OXLINT_PATH` names another). A project that runs oxlint itself can point it at oj instead: `OXLINT_TSGOLINT_PATH=$(which oj) oxlint --type-aware`.

## The oj store

`oj dev --store` keeps what a dev server builds in a per-user store, so a second worktree of the app, a second app on the same dependencies or a fresh sandbox starts warm instead of compiling what already exists on the machine. The idea, and why a per-user content-addressed store is the right shape for ephemeral sandboxes and agents, is in [JavaScript tooling for a world of ephemeral sandboxes](https://rapha.land/javascript-tooling-for-a-world-of-ephemeral-sandboxes/).

```sh
oj dev --store                                   # the store at $XDG_CACHE_HOME/oj/store (else ~/.cache/oj/store)
oj dev --store=/srv/oj-store                     # a directory of your choosing (also OJ_STORE_DIR)
oj store serve --port 5399                       # an HTTP substituter over the same store (--dir for another)
oj store verify [root]                           # two sessions on the store: compile, then hit and recompile every entry; exit 1 if any differs
OJ_STORE_REMOTE=http://host:5399 oj dev --store  # read through to it; OJ_STORE_PUSH=1 also pushes
```

How it works:

- `--store` is the one switch: it sets `OJ_STORE_DIR` for the server and every child process, and `oj dev` without it clears an inherited `OJ_STORE_DIR` for itself and its children. A plain `oj dev` writes nothing outside the app, computes no store keys and traces no plugin reads.
- A key covers the tool build (version plus a digest of its sources), the dependency epoch (lockfiles, patch files by content, package.json), the config graph, every tsconfig at the root, the PostCSS config and browserslist, the resolver settings, the root's place in its workspace, and the manifests and entry files of packages linked into `node_modules` from outside it (a workspace plugin). A stylesheet's `@import`ed files, the paths an import was looked for at first, and what its PostCSS plugins read or list are verified like a plugin's side reads.
- An entry is named by content, never by path: the module's source and every input that shapes its output (the compile mode and import stamps, the lockfiles, every `tsconfig*.json`, the config file and the files it imports, the PostCSS config, the env it inlines) hashed under a worktree-independent key. Paths inside an artifact are root-relative (`/src/App.tsx`) or workspace-relative (`/@fs/@mono/<rel>`), so two checkouts compute the same name and serve the same bytes, sourcemaps included. An artifact that still names a checkout (an import from outside the workspace) stays in that app's own cache.
- A warm hit is verified before it is served: the side files a plugin read while transforming (recorded through `node:fs` and the engine's file system) and the files an `import.meta.glob` expanded to are digested again, and a mismatch, a file that appeared or one that moved is a miss, never a stale serve. Plugins that collect state from every transform (UnoCSS's shape) keep app modules out of the store for the session.
- It holds the compiled module cache, the V8 bytecode cache of the plugin host, the TanStack Start client bundle (a cold worktree restores the generation its sources hash to) and the dependency URL ledger, so two checkouts bundling the same dependency bytes mint the same `/@oj-deps/...?v=` URLs.
- Writes are atomic and write-once: two servers on one store, or two pushers of one key, leave one whole entry and never a torn one. Temp files are created exclusively (never through a planted symlink). A store that cannot be written costs sharing, not correctness. A corrupt or foreign entry is dropped on read.
- The store directory is a trust boundary: it is created with mode 0700, and one owned by another user or writable by group or others is refused with one line on stderr (the server runs with its own cache instead). Entries are not signed; whoever can write the directory, or holds the wire's write token, decides what every reader serves.
- It is a cache with a budget: the modules directory is kept under 2 GiB (oldest entries first, once per boot, off the boot path) and temp files of killed processes are swept after an hour; the plugin host's bytecode directory has a 1 GiB budget when shared; the Start bundle store keeps a window of generations per app and config, protected by per-process pins that a running server refreshes every ten minutes and that lapse an hour after the process is gone.
- `oj store serve` publishes a store over HTTP with read and write bearer tokens (`OJ_STORE_READ_TOKEN`, `OJ_STORE_WRITE_TOKEN`; a dev server sends `OJ_STORE_TOKEN`), under a byte quota (`--max-bytes`, 10 GiB by default; a write past it is a 507). It stores only entries it could serve (relocatable module JSON; anything else is a 422), and `DELETE` under the write token purges a key. A dev server asks it only on a local miss of an unstamped key, at most 16 requests at a time, with a 2 s connect and 5 s fetch timeout; an answer slower than 500 ms counts as a failure, three in a row stop the asking, and after 30 s one probe decides whether to resume. With the store, a dependency bundle's committed URL version is derived from its bytes, so two machines that bundled the same bytes mint the same URLs and share the modules compiled against them. Pushes are queued (256 entries or 64 MiB; a full queue drops) and carry the module's source map with `sourcesContent`, so push only to a substituter as private as the checkout. A push the substituter refuses (409) carries the held entry's digest in `oj-store-digest`: the same bytes lost a race, other bytes under the same key are a compile of the same inputs that did not reproduce, which both sides count and log by module.
- `oj store verify [ROOT]` is the store's rebuild-and-compare (Nix's `--check` for module entries): a first session compiles and persists every module the crawl reaches, a second hits every entry, recompiles it anyway and compares what a browser would receive. A module whose recompile differs is reported with the plugins that ran, the fresh output is served, the entry on disk stands, and the command exits 1. Modules the store never shares (a collector plugin's app modules, entries over the trace-row budget) are counted as compiled afresh; with `OJ_STORE_REMOTE` and `OJ_STORE_PUSH`, entries the substituter already held with other bytes are reported too.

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
- [JavaScript tooling for a world of ephemeral sandboxes](https://rapha.land/javascript-tooling-for-a-world-of-ephemeral-sandboxes/): the design brief for the oj store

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
