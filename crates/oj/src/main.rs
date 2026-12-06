// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

mod build;
mod lint;
mod ssr_dev;
mod ssr_host;
mod start_bundle;
mod start_chunks;
mod start_dev;
mod start_host;
mod start_hot;
mod start_reloads;
mod start_routes;
mod stylex_plugin;

// Linking-only for now: build.rs exports the Node-API symbols these crates
// define, so they must be part of the binary (rustc drops unused crates from
// the link line otherwise). The JS engine that calls into them lands next.
use deno_core as _;
use deno_napi as _;

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "oj",
    version,
    about = "Experimental next generation frontend tooling"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Show debug logs: every oj scope, or only the comma-separated ones named
    /// (`--debug=boot,mem`). Vite's `--debug`: adds `oj:<scope>` to `DEBUG`.
    #[arg(
        short,
        long,
        global = true,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "*",
        value_name = "SCOPES"
    )]
    debug: Option<String>,
}

/// `DEBUG` with `--debug`'s scopes added, as Vite's bin does: `oj:*` for a bare
/// flag, else `oj:<scope>` each. Scopes it already names are not repeated (a
/// restart re-execs with both the flag and the `DEBUG` it set).
fn debug_with_scopes(debug: Option<&str>, scopes: &str) -> String {
    let mut names: Vec<String> = debug
        .unwrap_or_default()
        .split(',')
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .collect();
    for scope in scopes.split(',').filter(|s| !s.is_empty()) {
        let name = format!("oj:{scope}");
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(",")
}

#[derive(Subcommand)]
enum StoreCommand {
    /// Serve a store directory as a remote oj store (the HTTP substituter).
    /// Entries are write-once; an operator holding OJ_STORE_WRITE_TOKEN
    /// purges one with `DELETE /v1/ac/{ns}/{key}` (or `/v1/cas/{digest}`),
    /// which is the only way an entry leaves.
    Serve {
        /// Directory holding the served entries (created if missing). Without
        /// it: OJ_STORE_DIR, else the per-user store `oj dev --store` uses
        /// ($XDG_CACHE_HOME/oj/store, else ~/.cache/oj/store). The wire keeps
        /// its entries under ac/ and cas/ there, beside the local store's own.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        #[arg(long, default_value_t = 5399)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// The most bytes ac/ and cas/ together may hold (counted on boot, so
        /// it holds across restarts). A PUT that would go over answers 507
        /// and stores nothing.
        #[arg(long, value_name = "BYTES", default_value_t = oj_server::store_server::DEFAULT_MAX_BYTES)]
        max_bytes: u64,
    },
    /// Check that the store reproduces an app: a first session compiles and
    /// persists every module, a second hits every entry, recompiles it anyway
    /// and compares. A module whose recompile differs names the plugins that
    /// ran and fails the command (exit 1): one of them reads something the
    /// cache key cannot see. Uses the store `oj dev --store` uses
    /// (OJ_STORE_DIR, else the per-user store); with OJ_STORE_REMOTE and
    /// OJ_STORE_PUSH set, an entry the substituter already held with other
    /// bytes is reported too.
    Verify {
        /// The app root (default: the current directory).
        root: Option<PathBuf>,
        /// The config file, as `oj dev --config`.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Vite's `--mode` for the sessions (default `development`).
        #[arg(long)]
        mode: Option<String>,
    },
}

#[derive(Subcommand)]
enum Command {
    Dev {
        root: Option<PathBuf>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        ssr: Option<String>,
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
        host: Option<String>,
        #[arg(long)]
        config: Option<PathBuf>,
        /// Vite's `--mode` for the dev server (default `development`).
        #[arg(long)]
        mode: Option<String>,
        /// Use the oj store: compiled modules persist, and build output (the
        /// Start client bundle, codegen, V8 bytecode, dep URLs) is shared across
        /// worktrees through the per-user store at `$XDG_CACHE_HOME/oj/store`
        /// (else `~/.cache/oj/store`). An optional DIR relocates it (also
        /// `OJ_STORE_DIR`, which `--store` exports for every child process).
        #[arg(long, value_name = "DIR", num_args = 0..=1, require_equals = true)]
        store: Option<Option<PathBuf>>,
        /// Compile modules on demand instead of eagerly crawling the whole graph
        /// on boot. Opt-in: the eager crawl pre-compiles in parallel and warms
        /// HMR, which is usually the faster default; --lazy suits apps that
        /// code-split so the first route needs only a fraction of the graph.
        #[arg(long)]
        lazy: bool,
        /// Keep a TypeScript checker warm beside the dev server, for
        /// `oj dev-typecheck` and `/@oj/typecheck`.
        #[arg(long)]
        typecheck: bool,
    },
    Compile {
        file: PathBuf,
        #[arg(long)]
        prod: bool,
    },
    /// The oj store's wire: serve a store directory over HTTP so worktrees,
    /// CI, and sandboxes share one substituter. Reads are public unless
    /// OJ_STORE_READ_TOKEN is set; writes require OJ_STORE_WRITE_TOKEN.
    #[command(name = "store")]
    Store {
        #[command(subcommand)]
        action: StoreCommand,
    },
    /// Internal: run an ES module on the embedded JS engine and print its
    /// default export as JSON. Used by oj's own tests (the napi symbols the
    /// engine needs are only exported from this binary, so a cargo test
    /// binary cannot host the probe).
    #[command(name = "js-eval", hide = true)]
    JsEval {
        file: PathBuf,
        /// The engine root (bare imports resolve from its node_modules).
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Internal: run one Start one-shot script (route-tree regen) to
    /// completion on a fresh embedded engine, in a process of its own, then
    /// exit. The env pairs the script's `run(env)` receives arrive as JSON on
    /// stdin (they used to be spawn env; argv would print values in `ps`). A
    /// process per run keeps the generator's module state (and whatever the
    /// app's packages hold) out of the dev server.
    #[command(name = "start-script", hide = true)]
    StartScript {
        script: PathBuf,
        /// The engine root (bare imports resolve from its node_modules).
        #[arg(long)]
        root: PathBuf,
    },
    /// Internal: run one export of an oj-owned module (config extraction) on a
    /// fresh embedded engine, in a process of its own, then exit. The JSON
    /// payload arrives on stdin; the outcome envelope lands in `--result` (a
    /// file, so job code that prints cannot corrupt the channel). A process
    /// per job on purpose: a native addon the job loads (rolldown, under any
    /// vite 8 config) can crash the host when it is re-initialized after a
    /// previous engine in the same process was torn down.
    #[command(name = "engine-job", hide = true)]
    EngineJob {
        module: PathBuf,
        /// The engine root (bare imports resolve from its node_modules).
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        export: String,
        #[arg(long)]
        timeout_secs: u64,
        #[arg(long)]
        result: PathBuf,
    },
    Build {
        root: Option<PathBuf>,
        /// Output directory (default: dist). `--out` is accepted as an alias.
        #[arg(long = "outDir", alias = "out")]
        out: Option<PathBuf>,
        /// Build the given entry for server-side rendering; a bare `--ssr`
        /// is `build.ssr: true` (the configured inputs).
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        ssr: Option<String>,
        /// Set env mode (Vite's -m/--mode).
        #[arg(short = 'm', long)]
        mode: Option<String>,
        /// Use this vite.config instead of the one found in the root.
        #[arg(short = 'c', long)]
        config: Option<PathBuf>,
        /// Empty outDir even when it is outside the project root (Vite's
        /// --emptyOutDir); `--emptyOutDir false` never empties it.
        #[arg(long = "emptyOutDir", num_args = 0..=1, default_missing_value = "true")]
        empty_out_dir: Option<String>,
        /// Public base path (default: /).
        #[arg(long)]
        base: Option<String>,
        /// Directory under outDir to place assets in (default: assets).
        #[arg(long = "assetsDir")]
        assets_dir: Option<String>,
        /// Static asset base64 inline threshold in bytes (default: 4096).
        #[arg(long = "assetsInlineLimit")]
        assets_inline_limit: Option<u64>,
        /// Transpile target (default: baseline-widely-available).
        #[arg(long)]
        target: Option<String>,
        /// Output source maps: true | false | inline | hidden (default: false).
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        sourcemap: Option<String>,
        /// Enable/disable minification, or name the minifier (default: oxc).
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        minify: Option<String>,
        /// Emit the build manifest json (optionally under this file name).
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        manifest: Option<String>,
        /// Emit the ssr manifest json (optionally under this file name).
        #[arg(long = "ssrManifest", num_args = 0..=1, default_missing_value = "true")]
        ssr_manifest: Option<String>,
        /// Rebuild on changes (Vite's -w); not supported by oj yet.
        #[arg(short = 'w', long)]
        watch: bool,
        /// Vite's `--app` (builder mode). oj's build already covers every
        /// configured environment, so this is accepted as a no-op.
        #[arg(long)]
        app: bool,
    },
    Preview {
        root: Option<PathBuf>,
        /// The build output to serve (default: build.outDir). `--out` is an alias.
        #[arg(long = "outDir", alias = "out")]
        out: Option<PathBuf>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
        host: Option<String>,
        /// Use this vite.config instead of the one found in the root.
        #[arg(short = 'c', long)]
        config: Option<PathBuf>,
        /// Exit if the port is already in use (Vite's --strictPort).
        #[arg(long = "strictPort")]
        strict_port: bool,
        /// Open the browser on startup, optionally at a path (Vite's --open).
        #[arg(long, num_args = 0..=1, default_missing_value = "/")]
        open: Option<String>,
        /// Public base path (default: the config's `base`).
        #[arg(long)]
        base: Option<String>,
    },
    /// Ask the app's running `oj dev --typecheck` server for its warm,
    /// incremental check (as `tsc -b --noEmit`). Exits 0 when clean, 2 on type
    /// errors, 1 when it cannot check or no such server runs.
    #[command(name = "dev-typecheck")]
    DevTypecheck {
        root: Option<PathBuf>,
        /// A file changed since the server last saw it; re-read before the
        /// check. Repeatable.
        #[arg(long = "changed", value_name = "FILE")]
        changed: Vec<PathBuf>,
        /// Print the JSON report instead of tsc-style lines.
        #[arg(long)]
        json: bool,
    },
    /// Internal: the dev server's `--typecheck` checker, in a process of its
    /// own so nothing the checker does can take the server down. Speaks JSON
    /// lines on stdin/stdout (see oj_server's typecheck module).
    #[command(name = "typecheck-worker", hide = true)]
    TypecheckWorker { root: PathBuf },
    /// TypeScript's `tsc` on oj's built-in checker: takes tsc's command line
    /// (`oj typecheck -p tsconfig.json --noEmit`) and prints and exits as tsc
    /// does, for tools that call tsc or tsgo.
    #[command(disable_help_flag = true)]
    Typecheck {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// The project's oxlint with oj as its type-aware backend: takes oxlint's
    /// command line (`oj lint`, `oj lint --fix src`) and prints and exits as
    /// oxlint does. The rules that need types (`typescript/no-floating-promises`
    /// and the rest of tsgolint's) run on oj's built-in checker.
    #[command(disable_help_flag = true)]
    Lint {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Internal: the type-aware lint backend, as oxlint runs it
    /// (`<OXLINT_TSGOLINT_PATH> headless [flags]`, the payload on stdin).
    #[command(hide = true, disable_help_flag = true)]
    Headless {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// StyleX compiler: transform files, compile a project's sheet, or serve
    /// the resident compiler protocol (the standalone `fru` command set).
    Stylex {
        #[command(subcommand)]
        command: oj_stylex::cli::Command,
    },
}

/// Self-reap when the parent dev server dies. The one-shot child subcommands
/// (`start-script`, `engine-job`) only ever run as children of an `oj`
/// process; a SIGKILLed or crashed parent runs no drop (`kill_on_drop` never
/// fires), and an orphan would keep running its job — writing code caches and
/// reports into the app's `.oj-cache` — until the job ends, minutes later.
/// Same net as the plugin host's ppid watchdog: poll for a reparent (the ppid
/// CHANGING, not `== 1` — in a container the live parent can BE pid 1) and
/// exit. The job's output is worthless with the parent gone.
///
/// The spawner names itself in [`PARENT_PID_ENV`] so the comparison does not
/// depend on a snapshot taken here: a parent that dies while this process is
/// still loading (a debug binary on a slow CI disk takes over a second to
/// reach `main`) has already reparented it, and a snapshot would point at
/// the subreaper and never change — the child then ran its whole job, the
/// recurring ENOTEMPTY in the e2e teardowns. With the declared pid the first
/// poll catches that case before an engine boots or a code cache is written.
/// Without the variable (a hand-run child) the snapshot is the fallback.
#[cfg(unix)]
fn reap_on_parent_death() {
    let declared = std::env::var(PARENT_PID_ENV)
        .ok()
        .and_then(|v| v.parse::<libc::pid_t>().ok());
    let parent = declared.unwrap_or_else(|| unsafe { libc::getppid() });
    // Born an orphan: exit synchronously, BEFORE any work (an engine boot or a
    // code-cache write racing the poll thread is the ENOTEMPTY teardown class
    // this exists to close).
    if unsafe { libc::getppid() } != parent {
        std::process::exit(0);
    }
    std::thread::spawn(move || loop {
        if unsafe { libc::getppid() } != parent {
            std::process::exit(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    });
}

/// Set by every spawner of a one-shot child (`oj_server::plugins`,
/// `oj_server::preseed`, `start_dev`) to its own pid; read by
/// `reap_on_parent_death`.
#[cfg(unix)]
const PARENT_PID_ENV: &str = oj_server::plugins::PARENT_PID_ENV;
#[cfg(not(unix))]
fn reap_on_parent_death() {}

/// Raise the soft fd limit to the hard limit at startup, mirroring what the
/// process embedding this engine always had: Node bumps it in
/// `PlatformInit` (src/node.cc) and Deno's CLI in `cli/util/unix.rs`, and
/// the Node tooling the engine hosts is written against that raised limit —
/// TanStack's route generator alone opens hundreds of files concurrently,
/// while macOS hands a plain binary a soft cap of 256, so big-app boots
/// died in EMFILE storms Vite users never saw. Deno's shape exactly: an
/// infinite hard limit (macOS refuses soft = RLIM_INFINITY for NOFILE) is
/// binary-searched against the kernel's own rejections under a 1<<20
/// ceiling, a finite one is set directly, and failures leave the inherited
/// limit, as before.
fn raise_fd_limit() {
    #[cfg(unix)]
    // SAFETY: getrlimit/setrlimit with valid pointers to an owned rlimit.
    unsafe {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if 0 != libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) {
            return;
        }
        if limits.rlim_cur == libc::RLIM_INFINITY {
            return;
        }
        if limits.rlim_max == libc::RLIM_INFINITY {
            let mut min = limits.rlim_cur;
            let mut max = 1 << 20;
            while min + 1 < max {
                limits.rlim_cur = min + (max - min) / 2;
                match libc::setrlimit(libc::RLIMIT_NOFILE, &limits) {
                    0 => min = limits.rlim_cur,
                    _ => max = limits.rlim_cur,
                }
            }
            return;
        }
        if limits.rlim_cur < limits.rlim_max {
            limits.rlim_cur = limits.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limits);
        }
    }
}

/// The app root the agent detection should walk from, per subcommand: the
/// user-facing commands' parsed root (clap's own semantics, so flags can
/// never be misread as a root), and None for internal one-shot children
/// (`engine-job`, `start-script`, `js-eval`, `compile`), which always inherit
/// the parent oj's environment and must not pay a filesystem walk before the
/// orphan-reap gate.
fn agent_detection_root(command: &Command) -> Option<Option<&PathBuf>> {
    match command {
        Command::Dev { root, .. } | Command::Build { root, .. } | Command::Preview { root, .. } => {
            Some(root.as_ref())
        }
        _ => None,
    }
}

/// The app's package manager, as `npm_config_user_agent` would present it.
/// Vite prefix-matches the manager NAME, but the VERSION matters too:
/// ecosystem tools version-gate on the agent (yarn classic vs berry is
/// `version.startsWith('1.')`), so the `packageManager` field's real version
/// wins and lockfile-shape detection picks a representative one, sniffing the
/// lockfile where the major is knowable (Berry keeps a yarn.lock; pnpm 8
/// writes lockfileVersion 6). The tail is a parseable `tool/version` field
/// (`oj/<version>`), never prose, because consumers split the agent on
/// spaces. Detection walks up from the parsed app root and stops at a `.git`
/// DIRECTORY (a `.git` file is a submodule or worktree whose workspace
/// lockfile legitimately lives above) or at $HOME when the walk started below
/// it: this value is pinned into every child's environment, so a stray
/// lockfile in an unrelated ancestor (an accidental `npm i` in $HOME) must
/// never win. Best effort by design: returning None leaves the environment
/// untouched.
fn detect_package_manager_agent(root_arg: Option<&PathBuf>) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let mut dir = match root_arg {
        Some(arg) => {
            let p = cwd.join(arg);
            if p.is_dir() {
                p
            } else {
                cwd.clone()
            }
        }
        // Mirror the CLI's default root: the current directory.
        None => cwd.clone(),
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let started_below_home = home
        .as_deref()
        .is_some_and(|h| dir.starts_with(h) && dir != h);
    loop {
        // $HOME itself is never scanned when the walk started below it: its
        // stray lockfiles are another project's (or nobody's).
        if started_below_home && home.as_deref() == Some(dir.as_path()) {
            return None;
        }
        if let Ok(pkg) = std::fs::read_to_string(dir.join("package.json")) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&pkg) {
                if let Some(pm) = v.get("packageManager").and_then(|p| p.as_str()) {
                    let mut parts = pm.splitn(2, '@');
                    let name = parts.next().unwrap_or_default();
                    // `pnpm@9.0.0+sha512...`: the hash suffix is not part of
                    // the version tools parse.
                    let version = parts
                        .next()
                        .map(|v| v.split('+').next().unwrap_or(v))
                        .filter(|v| !v.is_empty())
                        .unwrap_or("0.0.0");
                    if !name.is_empty() {
                        return Some(format!("{name}/{version} oj/{}", env!("CARGO_PKG_VERSION")));
                    }
                }
            }
        }
        // One shared manager mapping (oj_server::preseed keeps the
        // change-stamp superset next to it); the versions are representative,
        // not tracked: only the MAJOR gates anything downstream, and the two
        // knowable majors are sniffed from the lockfile itself.
        for (file, manager, version) in oj_server::PACKAGE_MANAGER_LOCKFILES {
            let path = dir.join(file);
            if path.exists() {
                let version = sniffed_manager_version(&path, manager, version);
                return Some(format!(
                    "{manager}/{version} oj/{}",
                    env!("CARGO_PKG_VERSION")
                ));
            }
        }
        // A repo boundary ends the walk: this dir was the app's repo and it
        // answered nothing; an ancestor's lockfile is another project's. A
        // `.git` FILE is a submodule or worktree, whose workspace lockfile
        // legitimately lives above -- only a `.git` directory stops.
        if dir.join(".git").is_dir() || !dir.pop() {
            return None;
        }
    }
}

/// The representative version, upgraded where the lockfile states its major:
/// Berry never dropped yarn.lock (its `__metadata:` header disambiguates
/// classic 1.x from 4.x, the split `version.startsWith('1.')` gates care
/// about), and pnpm 8 writes `lockfileVersion: '6`.
fn sniffed_manager_version(path: &std::path::Path, manager: &str, default_version: &str) -> String {
    let head = || -> Option<String> {
        use std::io::Read;
        let mut buf = vec![0u8; 4096];
        let n = std::fs::File::open(path).ok()?.read(&mut buf).ok()?;
        buf.truncate(n);
        Some(String::from_utf8_lossy(&buf).into_owned())
    };
    match (manager, path.file_name().and_then(|n| n.to_str())) {
        ("yarn", Some("yarn.lock")) => {
            if head().is_some_and(|h| h.contains("__metadata:")) {
                "4.0.0".to_string()
            } else {
                default_version.to_string()
            }
        }
        ("pnpm", Some("pnpm-lock.yaml" | "lock.yaml")) => {
            if head().is_some_and(|h| {
                h.contains("lockfileVersion: '6") || h.contains("lockfileVersion: 6")
            }) {
                "8.0.0".to_string()
            } else {
                default_version.to_string()
            }
        }
        _ => default_version.to_string(),
    }
}

/// The store `--store` turns on: its DIR when given, else the `OJ_STORE_DIR`
/// already in the environment (a CI job, a test harness pointing every oj at
/// one store), else the user's cache dir.
/// The commands a user runs that have no `--store`: a dev server without
/// the flag and the one-shot commands (`oj store serve` keeps its own dir). The commands a server spawns for
/// itself (engine jobs, scripts, the type checker) inherit its choice.
fn clears_store_dir(command: &Command) -> bool {
    matches!(
        command,
        Command::Dev { store: None, .. }
            | Command::Build { .. }
            | Command::Preview { .. }
            | Command::Lint { .. }
            | Command::Typecheck { .. }
    )
}

fn store_dir_for(
    flag: Option<&std::path::Path>,
    env: Option<PathBuf>,
    default: Option<PathBuf>,
) -> Option<PathBuf> {
    let non_empty = |p: PathBuf| (!p.as_os_str().is_empty()).then_some(p);
    flag.map(std::path::Path::to_path_buf)
        .and_then(non_empty)
        .or_else(|| env.and_then(non_empty))
        .or(default)
}

/// Where `--store` keeps the shared store when neither a DIR nor
/// `OJ_STORE_DIR` says: `$XDG_CACHE_HOME/oj/store`, else
/// `$HOME/.cache/oj/store`. Read before the env snapshot, like the other
/// startup env access in `main`.
fn default_store_dir() -> Option<PathBuf> {
    let non_empty = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(xdg) = non_empty("XDG_CACHE_HOME") {
        return Some(PathBuf::from(xdg).join("oj/store"));
    }
    non_empty("HOME").map(|home| PathBuf::from(home).join(".cache/oj/store"))
}

/// The root when none is named: the current directory, as in Vite
/// (`config.root ? path.resolve(config.root) : process.cwd()`). A folder the
/// app happens to hold, `playground/` say, is never picked in its place.
fn default_root() -> PathBuf {
    PathBuf::from(".")
}

fn main() -> anyhow::Result<()> {
    raise_fd_limit();
    // `oj typecheck` takes tsc's command line, which clap cannot parse: every
    // argument goes to the tsc driver as it is (`oj typecheck --help` is tsc's).
    // `oj lint` takes oxlint's command line and `oj headless` what oxlint
    // passes its backend, the same way: clap would drop a `--` on the way.
    // They run before the dev server's environment below is set: the oxlint
    // `oj lint` starts (built on mimalloc) is not handed the server's tuning.
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    let rest = || -> Vec<String> { args.map(|arg| arg.to_string_lossy().into_owned()).collect() };
    match command.as_ref().and_then(|c| c.to_str()) {
        Some("typecheck") => std::process::exit(oj_typecheck::tsc(rest()).into()),
        Some("lint") => std::process::exit(lint::lint(rest())),
        Some("headless") => std::process::exit(lint::headless(rest()).into()),
        _ => {}
    }
    // The npm rolldown binding the plugin host loads (Vite 8 runs on it)
    // ships mimalloc, which keeps the arena memory rolldown's idle worker
    // threads freed (rolldown#10985, #11143): a Cloudflare Start app's dev
    // server holds hundreds of MB of it after the worker environment's first
    // compile. Purging freed arenas right away returns it, the workaround
    // those issues measure. mimalloc reads it when the addon loads, before
    // any engine exists; a user-set value wins.
    if std::env::var_os("MIMALLOC_ARENA_PURGE_MULT").is_none() {
        std::env::set_var("MIMALLOC_ARENA_PURGE_MULT", "0");
    }
    // Vite sorts its lockfile-format preference by `npm_config_user_agent`
    // (optimizer/index.ts), which every package-manager launch sets and a
    // bare binary launch does not. Agentless, the list REVERSES: a pnpm app
    // with both node_modules/.pnpm/lock.yaml (content-only hash) and a stray
    // node_modules/.package-lock.json gets the npm entry, whose hash appends
    // the patches-dir MTIME — and oj's embedded engine truncates mtimeMs to
    // whole milliseconds (deno_io::FsStat carries i64 ms) where Node keeps
    // the fraction, so the optimizer's lockfileHash never matches a
    // pnpm-launched Vite's and node_modules/.vite is re-bundled on every
    // launcher switch. Present the app's own package manager instead, the
    // way its `pnpm dev` would; a set agent (any PM wrapper) always wins.
    // Parsed before the runtime exists (still single-threaded, so set_var
    // below stays safe; --help/--version now exit without spinning it up).
    // The parsed CLI is the single source for the app root: a second argv
    // parser would drift from clap the moment a flag is added.
    let cli = Cli::parse();
    if let Some(scopes) = &cli.debug {
        let debug = std::env::var("DEBUG").ok();
        std::env::set_var("DEBUG", debug_with_scopes(debug.as_deref(), scopes));
    }
    // Synchronous and self-contained (its own worker threads, no engine), so
    // it runs before any runtime exists, on an env snapshot of its own.
    let cli = match cli.command {
        Command::Stylex { command } => {
            oj_env::init();
            oj_stylex::cli::run(command);
            return Ok(());
        }
        command => Cli { command, ..cli },
    };
    // An EMPTY agent counts as unset: Vite's lockfile-preference sort treats
    // "" exactly like a missing agent (falsy), so leaving it would keep the
    // reversal this preset exists to fix.
    let agent_unset = std::env::var_os("npm_config_user_agent")
        .map(|v| v.is_empty())
        .unwrap_or(true);
    if agent_unset {
        if let Some(root) = agent_detection_root(&cli.command) {
            if let Some(agent) = detect_package_manager_agent(root) {
                std::env::set_var("npm_config_user_agent", agent);
            }
        }
    }
    // Before any in-process engine boots (each really chdirs to its app root):
    // a restart must re-resolve relative CLI args against the directory oj was
    // launched from, not wherever a plugin host moved the process.
    oj_server::capture_startup_cwd();
    // One-shot children (`engine-job` / `start-script`) reap on parent death.
    // This must run while the process is single-threaded: the reaper reads
    // AND REMOVES the spawner's pid variable (anything the child spawns must
    // not inherit it and self-reap against the wrong ancestor), and mutating
    // environ with live threads is the POSIX getenv/setenv race.
    #[cfg(unix)]
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("engine-job") | Some("start-script") | Some("typecheck-worker")
    ) {
        reap_on_parent_death();
        std::env::remove_var(PARENT_PID_ENV);
    }
    // `--store` turns the oj store on for this process and every child (the
    // engine, the plugin host, one-shot builders all read OJ_STORE_DIR), so
    // the store's dir is exported before the snapshot below: the given DIR,
    // else the user's cache dir.
    // Without the flag the store is off, wherever `OJ_STORE_DIR` points: the
    // variable is cleared for this process and its children (the engine,
    // the plugin host, the builders), so nothing of theirs is shared either.
    // The commands a server spawns keep what it exported.
    if clears_store_dir(&cli.command) {
        std::env::remove_var("OJ_STORE_DIR");
    }
    // `store verify` runs its sessions with the store on, in the same
    // directory `--store` without a DIR would use.
    let store_flag = match &cli.command {
        Command::Dev {
            store: Some(store), ..
        } => Some((store.as_deref(), "--store")),
        Command::Store {
            action: StoreCommand::Verify { .. },
        } => Some((None, "store verify")),
        _ => None,
    };
    if let Some((flag, what)) = store_flag {
        let dir = store_dir_for(
            flag,
            std::env::var_os("OJ_STORE_DIR").map(PathBuf::from),
            default_store_dir(),
        );
        match dir {
            Some(dir) => std::env::set_var("OJ_STORE_DIR", dir),
            None => {
                eprintln!(
                    "oj: {what}: no store directory (set OJ_STORE_DIR, XDG_CACHE_HOME or HOME)"
                );
                std::process::exit(2);
            }
        }
    }
    // The startup writes above are oj's only direct process-env access. Snapshot
    // the env now, still single-threaded: everything after reads `oj_env::get()`.
    oj_env::init();
    oj_diag::set_json_output(oj_env::get().knobs.log_json);
    oj_diag::install_panic_hook();
    // The dev server's type checker child: no runtime, no export of its own.
    if let Command::TypecheckWorker { root } = &cli.command {
        oj_server::typecheck_worker(root);
        return Ok(());
    }
    // One-shot children inherit OJ_OTEL; the process that spawned them owns
    // the export.
    if !matches!(
        cli.command,
        Command::EngineJob { .. } | Command::StartScript { .. }
    ) {
        oj_server::otel::init();
    }
    // Commands that return (build, preview, a failed boot) and panics that
    // unwind out of here; the dev server's exits shut down on their own paths.
    let _otel = ShutdownOtelOnDrop;
    // Rolldown's builds run beside the main runtime, on one sized like its
    // npm binding's (see oj_server::rolldown_runtime). Dropped after the main
    // runtime, outside async code.
    let rolldown = oj_server::rolldown_runtime::build()?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(oj_compiler::COMPILE_STACK_SIZE)
        .build()?
        .block_on(run(cli, rolldown.handle().clone()))
}

struct ShutdownOtelOnDrop;

impl Drop for ShutdownOtelOnDrop {
    fn drop(&mut self) {
        oj_server::otel::shutdown();
    }
}

async fn run(cli: Cli, rolldown: tokio::runtime::Handle) -> anyhow::Result<()> {
    // One-shot engine jobs (config extraction) run in `oj engine-job`
    // children: a native addon a job loads can crash the process when it is
    // re-initialized after an earlier engine died (napi-rs before 3.10).
    if let Ok(exe) = std::env::current_exe() {
        oj_server::plugins::engine_jobs_via_subprocess(exe);
    }
    match cli.command {
        Command::Dev {
            root,
            port,
            ssr,
            host,
            config,
            mode,
            store,
            lazy,
            typecheck,
        } => {
            let root = root.unwrap_or_else(default_root);
            let runtime_env = oj_server::RuntimeEnvConfig::from_knobs(&oj_env::get().knobs)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(entry) = ssr {
                if runtime_env.is_some() {
                    eprintln!("oj: OJ_RUNTIME_ENV_KEYS is not applied by `oj dev --ssr` yet; the keys keep their literals");
                }
                ssr_dev::ssr_dev(root, entry, port, host, typecheck, rolldown).await
            } else if oj_server::is_tanstack_start_app(&root) {
                if runtime_env.is_some() {
                    eprintln!("oj: OJ_RUNTIME_ENV_KEYS is not applied to a TanStack Start app yet; the keys keep their literals");
                }
                start_dev::start_dev(
                    root,
                    port,
                    host,
                    config,
                    mode,
                    typecheck,
                    store.is_some(),
                    rolldown,
                )
                .await
            } else {
                oj_server::DevServer {
                    root,
                    port,
                    host,
                    config,
                    lazy,
                    typecheck,
                    mode,
                    store: store.is_some(),
                    verify: false,
                    runtime_env,
                    rolldown,
                }
                .run()
                .await
            }
        }
        Command::JsEval { file, root } => {
            let root = root
                .unwrap_or_else(|| PathBuf::from("."))
                .canonicalize()
                .context("engine root not found")?;
            let mut config = oj_js::EngineConfig::new(&root);
            config.code_cache_dir = Some(oj_server::engine_code_cache_dir(&root));
            let engine =
                oj_js::JsEngine::spawn(config, None, None).map_err(|e| anyhow::anyhow!("{e}"))?;
            let value = engine
                .eval(oj_js::EvalInput::Path(file), None)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{value}");
            Ok(())
        }
        Command::StartScript { script, root } => {
            // A one-shot child: the parent waits on its exit.
            oj_js::code_cache::consume_only();
            let root = root.canonicalize().context("engine root not found")?;
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut buf)
                .context("start-script env on stdin")?;
            let env: Vec<(String, String)> =
                serde_json::from_str(&buf).context("start-script env json")?;
            let scripts = start_host::ScriptEngine::new(&root)?;
            scripts.run_async(&script, &env, "start script").await
        }
        Command::EngineJob {
            module,
            root,
            export,
            timeout_secs,
            result,
        } => {
            oj_js::code_cache::consume_only();
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut buf)
                .context("engine-job payload on stdin")?;
            let payload: serde_json::Value =
                serde_json::from_str(&buf).context("engine-job payload json")?;
            // A job failure travels inside the envelope; a nonzero exit is
            // reserved for the harness itself (or a native addon crash).
            // 0 = unbounded (the spawner's wait owns patience and logging).
            let outcome = oj_server::plugins::run_engine_job_in_process(
                &root,
                &module,
                &export,
                payload,
                (timeout_secs > 0).then(|| std::time::Duration::from_secs(timeout_secs)),
            );
            let envelope = oj_server::plugins::engine_job_envelope(&outcome);
            std::fs::write(&result, serde_json::to_string(&envelope)?)
                .context("engine-job result write")?;
            Ok(())
        }
        Command::Store { action } => match action {
            StoreCommand::Serve {
                dir,
                port,
                host,
                max_bytes,
            } => {
                // The same dir `oj dev --store` lands in, never one made
                // beside whatever the shell happens to be in.
                let Some(dir) = store_dir_for(
                    dir.as_deref(),
                    std::env::var_os("OJ_STORE_DIR").map(PathBuf::from),
                    default_store_dir(),
                ) else {
                    eprintln!(
                        "oj store serve: no store directory (pass --dir, or set OJ_STORE_DIR, XDG_CACHE_HOME or HOME)"
                    );
                    std::process::exit(2);
                };
                if let Err(e) = oj_server::store_server::serve(dir, &host, port, max_bytes).await {
                    eprintln!("oj store: {e}");
                    std::process::exit(1);
                }
                Ok(())
            }
            StoreCommand::Verify { root, config, mode } => {
                let run = oj_server::store_verify::run(oj_server::store_verify::VerifyRequest {
                    root: root.unwrap_or_else(default_root),
                    config,
                    mode,
                    rolldown,
                })
                .await?;
                print!("{run}");
                if !run.passed() {
                    std::process::exit(1);
                }
                Ok(())
            }
        },
        Command::Compile { file, prod } => {
            let source = std::fs::read_to_string(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            let opts = if prod {
                oj_compiler::CompileOptions::prod()
            } else {
                oj_compiler::CompileOptions::dev()
            };
            let output = oj_compiler::compile(&file, &source, &opts)?;
            println!("{}", output.code);
            Ok(())
        }
        Command::Typecheck { args } => std::process::exit(oj_typecheck::tsc(args).into()),
        Command::Lint { args } => std::process::exit(lint::lint(args)),
        Command::Headless { args } => std::process::exit(lint::headless(args).into()),
        Command::DevTypecheck {
            root,
            changed,
            json,
        } => {
            // The root `oj dev` serves when none is named.
            let root = root.unwrap_or_else(default_root);
            // Relative to where the command runs, as any CLI path argument.
            let changed: Vec<PathBuf> = changed
                .iter()
                .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
                .collect();
            let answer = match oj_server::typecheck_via_server(&root, &changed).await {
                Ok(answer) => answer,
                Err(e) => {
                    eprintln!("oj dev-typecheck: {e}");
                    std::process::exit(1)
                }
            };
            // A closed stdout (`oj dev-typecheck | head`) ends the output, not the command.
            use std::io::Write as _;
            let mut stdout = std::io::stdout().lock();
            let _ = if json {
                writeln!(stdout, "{answer}")
            } else {
                write!(stdout, "{}", answer["text"].as_str().unwrap_or_default())
            };
            let code = match answer["status"].as_str() {
                Some("ok") => 0,
                Some("errors") => 2,
                _ => {
                    if !json {
                        eprintln!(
                            "oj dev-typecheck: {}",
                            answer["reason"].as_str().unwrap_or("the check failed")
                        );
                    }
                    1
                }
            };
            let _ = stdout.flush();
            std::process::exit(code)
        }
        Command::Stylex { .. } => unreachable!("`oj stylex` runs before the runtime starts"),
        Command::TypecheckWorker { .. } => {
            unreachable!("`oj typecheck-worker` runs before the runtime starts")
        }
        Command::Build {
            root,
            out,
            ssr,
            mode,
            config,
            empty_out_dir,
            base,
            assets_dir,
            assets_inline_limit,
            target,
            sourcemap,
            minify,
            manifest,
            ssr_manifest,
            watch,
            app: _,
        } => {
            let root = root.unwrap_or_else(default_root);
            let config = resolve_config_arg(&root, config);
            let cli = build::CliOptions {
                out,
                ssr,
                empty_out_dir: empty_out_dir.map(|v| v != "false"),
                mode: mode.clone(),
                base,
                assets_dir,
                assets_inline_limit,
                target,
                sourcemap,
                minify,
                manifest,
                ssr_manifest,
                watch,
                config,
            };
            if oj_server::is_tanstack_start_app(&root) {
                let mode = mode.unwrap_or_else(|| "production".to_string());
                start_dev::start_build(root, &mode, cli, rolldown).await
            } else {
                build::build(root, mode.as_deref(), &rolldown, cli).await
            }
        }
        Command::Preview {
            root,
            out,
            port,
            host,
            // Accepted for Vite CLI parity; nothing on the preview path reads
            // a config file (the old global was set here but never consulted).
            config: _,
            strict_port,
            open,
            base,
        } => {
            let root = root
                .unwrap_or_else(default_root)
                .canonicalize()
                .with_context(|| "app root not found")?;
            let config = oj_config::load(&root).map_err(|e| anyhow::anyhow!("{e}"))?;
            let out_dir = out
                .or_else(|| {
                    config
                        .build
                        .as_ref()
                        .and_then(|b| b.out_dir.as_ref())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| PathBuf::from("dist"));
            let out_dir = if out_dir.is_absolute() {
                out_dir
            } else {
                root.join(out_dir)
            };
            let mut opts = preview_options(&config, out_dir);
            if let Some(p) = port {
                opts.port = p;
            }
            if let Some(h) = host {
                opts.host = Some(h);
            }
            if let Some(b) = base {
                opts.base = b;
            }
            if strict_port {
                opts.strict_port = true;
            }
            if let Some(o) = open {
                opts.open = Some(o);
            }
            oj_server::preview(opts).await
        }
    }
}

/// Vite's `resolvePreviewOptions`: every preview option falls back to the
/// `server` one except the port (4173), so dev and preview run side by side.
fn preview_options(config: &oj_config::OjConfig, out_dir: PathBuf) -> oj_server::PreviewOptions {
    let preview = config.preview.clone().unwrap_or_default();
    let server = config.server.clone().unwrap_or_default();
    if preview.proxy.as_ref().is_some_and(|p| !p.is_null()) || server.proxy.is_some() {
        eprintln!("oj preview: (!) preview.proxy / server.proxy is not applied by the preview server yet.");
    }
    let open = match preview.open.as_ref() {
        Some(serde_json::Value::Bool(true)) => Some("/".to_string()),
        Some(serde_json::Value::String(p)) => Some(p.clone()),
        Some(_) => None,
        None => server.open.filter(|o| *o).map(|_| "/".to_string()),
    };
    let base = config.base.clone().unwrap_or_else(|| "/".into());
    let base = if base.is_empty() || base.starts_with('.') {
        "/".to_string()
    } else {
        format!("/{}/", base.trim_matches('/')).replace("//", "/")
    };
    oj_server::PreviewOptions {
        dir: out_dir,
        port: preview.port.unwrap_or(4173),
        base,
        headers: preview
            .headers
            .or(server.headers)
            .map(|m| m.into_iter().collect())
            .unwrap_or_default(),
        host: preview.host.or(server.host),
        strict_port: preview.strict_port.or(server.strict_port).unwrap_or(false),
        open,
        cors: preview.cors.or(server.cors),
        allowed_hosts: preview.allowed_hosts.or(server.allowed_hosts),
        spa_fallback: config.app_type.as_deref().unwrap_or("spa") == "spa",
        assets_dir: oj_config::build_assets_dir(config),
        https: preview.https.or(server.https),
    }
}

/// `--config <file>`: use that vite.config instead of the one found in the root
/// (Vite's `--config`). Relative paths resolve against the app root.
fn resolve_config_arg(root: &std::path::Path, config: Option<PathBuf>) -> Option<PathBuf> {
    config.map(|cfg| {
        if cfg.is_absolute() {
            cfg
        } else {
            root.join(cfg)
        }
    })
}

#[cfg(test)]
mod store_flag_tests {
    use super::*;
    use clap::Parser;
    use std::path::Path;

    fn parse_dev(args: &[&str]) -> (Option<Option<PathBuf>>, Option<PathBuf>) {
        let cli = Cli::try_parse_from(args).expect("parse");
        match cli.command {
            Command::Dev { store, root, .. } => (store, root),
            _ => panic!("expected dev"),
        }
    }

    #[test]
    fn user_commands_without_the_flag_clear_the_store_dir_and_children_keep_it() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).expect("parse").command;
        assert!(clears_store_dir(&parse(&["oj", "dev", "app"])));
        assert!(!clears_store_dir(&parse(&["oj", "dev", "--store", "app"])));
        assert!(clears_store_dir(&parse(&["oj", "build", "app"])));
        assert!(!clears_store_dir(&parse(&["oj", "store", "serve"])));
        assert!(!clears_store_dir(&parse(&[
            "oj",
            "typecheck-worker",
            "app"
        ])));
    }

    #[test]
    fn bare_store_enables_without_eating_the_root() {
        let (store, root) = parse_dev(&["oj", "dev", "--store", "app"]);
        assert_eq!(store, Some(None), "bare --store carries no dir");
        assert_eq!(
            root.as_deref(),
            Some(Path::new("app")),
            "the positional stays the root"
        );
    }

    #[test]
    fn store_with_a_dir_requires_equals_and_carries_it() {
        let (store, root) = parse_dev(&["oj", "dev", "--store=/shared/oj", "app"]);
        assert_eq!(store, Some(Some(PathBuf::from("/shared/oj"))));
        assert_eq!(root.as_deref(), Some(Path::new("app")));
    }

    #[test]
    fn absent_store_stays_none() {
        let (store, _) = parse_dev(&["oj", "dev"]);
        assert_eq!(store, None);
    }

    #[test]
    fn the_store_dir_is_the_flags_then_the_environments_then_the_default() {
        let p = |s: &str| Some(PathBuf::from(s));
        let env = p("/env/store");
        let default = p("/home/u/.cache/oj/store");
        assert_eq!(
            store_dir_for(Some(Path::new("/flag")), env.clone(), default.clone()),
            p("/flag")
        );
        assert_eq!(
            store_dir_for(None, env.clone(), default.clone()),
            p("/env/store"),
            "a bare --store keeps the store the environment names"
        );
        assert_eq!(
            store_dir_for(Some(Path::new("")), env, default.clone()),
            p("/env/store")
        );
        assert_eq!(store_dir_for(None, p(""), default.clone()), default);
        assert_eq!(store_dir_for(None, None, None), None);
    }

    // `store serve` names no directory of its own: without --dir it goes
    // where `oj dev --store` goes (the same store_dir_for chain), never to
    // an `oj-store/` made beside whatever the shell is in.
    #[test]
    fn store_verify_takes_a_root_a_config_and_a_mode() {
        let parse = |args: &[&str]| match Cli::try_parse_from(args).expect("parse").command {
            Command::Store {
                action: StoreCommand::Verify { root, config, mode },
            } => (root, config, mode),
            _ => panic!("expected store verify"),
        };
        assert_eq!(parse(&["oj", "store", "verify"]), (None, None, None));
        assert_eq!(
            parse(&[
                "oj",
                "store",
                "verify",
                "apps/web",
                "--config",
                "vite.ci.ts",
                "--mode",
                "staging"
            ]),
            (
                Some(PathBuf::from("apps/web")),
                Some(PathBuf::from("vite.ci.ts")),
                Some("staging".to_string())
            )
        );
        // The store it verifies is the one `--store` would use: the command
        // keeps an inherited OJ_STORE_DIR, as `store serve` does.
        let verify = Cli::try_parse_from(["oj", "store", "verify"])
            .expect("parse")
            .command;
        assert!(!clears_store_dir(&verify));
    }

    #[test]
    fn store_serve_takes_no_dir_of_its_own_and_a_quota() {
        let parse = |args: &[&str]| match Cli::try_parse_from(args).expect("parse").command {
            Command::Store {
                action: StoreCommand::Serve { dir, max_bytes, .. },
            } => (dir, max_bytes),
            _ => panic!("expected store serve"),
        };
        assert_eq!(
            parse(&["oj", "store", "serve"]),
            (None, oj_server::store_server::DEFAULT_MAX_BYTES)
        );
        assert_eq!(
            parse(&[
                "oj",
                "store",
                "serve",
                "--dir",
                "/srv/oj",
                "--max-bytes",
                "1024"
            ]),
            (Some(PathBuf::from("/srv/oj")), 1024)
        );
        let default = Some(PathBuf::from("/home/u/.cache/oj/store"));
        assert_eq!(
            store_dir_for(None, None, default.clone()),
            default,
            "no --dir: the per-user store"
        );
        assert_eq!(
            store_dir_for(None, Some(PathBuf::from("/ci/store")), default),
            Some(PathBuf::from("/ci/store")),
            "no --dir: OJ_STORE_DIR before the per-user store"
        );
    }

    #[test]
    fn the_old_cache_flags_are_gone() {
        for flag in ["--enable-cache", "--no-cache"] {
            assert!(Cli::try_parse_from(["oj", "dev", flag]).is_err(), "{flag}");
        }
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn preview_options_inherit_from_server_except_port() {
        let config: oj_config::OjConfig = serde_json::from_str(
            r#"{"base":"app","appType":"mpa","build":{"assetsDir":"static"},
                "server":{"port":3000,"strictPort":true,"open":true,"host":"0.0.0.0","cors":false,"allowedHosts":["a.test"],"headers":{"x-a":"1"}},
                "preview":{"headers":{"x-b":"2"}}}"#,
        )
        .unwrap();
        let o = preview_options(&config, PathBuf::from("dist"));
        assert_eq!(o.port, 4173, "the port never inherits from server");
        assert_eq!(o.base, "/app/");
        assert!(o.strict_port);
        assert_eq!(o.open.as_deref(), Some("/"));
        assert_eq!(o.host.as_deref(), Some("0.0.0.0"));
        assert!(matches!(o.cors, Some(oj_config::CorsConfig::Toggle(false))));
        assert!(
            matches!(o.allowed_hosts, Some(oj_config::AllowedHosts::List(ref l)) if l == &["a.test"])
        );
        assert_eq!(
            o.headers,
            vec![("x-b".to_string(), "2".to_string())],
            "preview.headers wins over server.headers"
        );
        assert!(!o.spa_fallback, "appType mpa has no index.html fallback");
        assert_eq!(o.assets_dir, "static");

        let config: oj_config::OjConfig =
            serde_json::from_str(r#"{"preview":{"port":5000,"open":"/docs","strictPort":false},"server":{"strictPort":true}}"#).unwrap();
        let o = preview_options(&config, PathBuf::from("dist"));
        assert_eq!(o.port, 5000);
        assert_eq!(o.open.as_deref(), Some("/docs"));
        assert!(!o.strict_port, "an explicit preview.strictPort wins");
        assert!(o.spa_fallback);
        assert_eq!(o.base, "/");
    }
}

#[cfg(test)]
mod debug_flag_tests {
    use super::*;
    use clap::CommandFactory;

    fn debug_of(args: &[&str]) -> Option<String> {
        Cli::try_parse_from(args).unwrap().debug
    }

    // Vite's `--debug [feat]`, with `=` so a bare flag never swallows the root.
    #[test]
    fn debug_is_a_global_flag_with_optional_scopes() {
        Cli::command().debug_assert();
        assert_eq!(debug_of(&["oj", "dev"]), None);
        assert_eq!(debug_of(&["oj", "dev", "--debug"]).as_deref(), Some("*"));
        assert_eq!(debug_of(&["oj", "--debug", "dev"]).as_deref(), Some("*"));
        assert_eq!(debug_of(&["oj", "build", "-d"]).as_deref(), Some("*"));
        assert_eq!(
            debug_of(&["oj", "dev", "--debug=boot,mem", "web"]).as_deref(),
            Some("boot,mem")
        );
        let Command::Dev { root, .. } = Cli::try_parse_from(["oj", "dev", "--debug", "web"])
            .unwrap()
            .command
        else {
            panic!("not dev");
        };
        assert_eq!(
            root,
            Some(PathBuf::from("web")),
            "a bare --debug leaves the root"
        );
    }

    #[test]
    fn debug_scopes_add_to_the_debug_variable_once() {
        assert_eq!(debug_with_scopes(None, "*"), "oj:*");
        assert_eq!(debug_with_scopes(None, "boot,mem"), "oj:boot,oj:mem");
        assert_eq!(debug_with_scopes(Some("vite:*"), "boot"), "vite:*,oj:boot");
        assert_eq!(debug_with_scopes(Some("oj:boot"), "boot"), "oj:boot");
    }
}
