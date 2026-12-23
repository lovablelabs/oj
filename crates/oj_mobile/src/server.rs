// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! One dev server per process, started and stopped by the host app: the
//! supervisor behind the C ABI. The server is `oj dev`'s (`DevServer`) on
//! runtimes of its own, so the host's threads never run it, and a restart it
//! asks for (a config file changed) is a stop and a start in this process,
//! where `oj dev` would exec itself: an app cannot.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;

pub use oj_server::FileChanges;

/// What a start takes, beside the root.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StartOptions {
    /// The port to bind; 0 or unset takes the config's, then 5199, moving up
    /// while the port is busy.
    pub port: u16,
    /// `server.host`; unset binds the loopback interface, which is where a
    /// WebView in the same app reaches the server.
    pub host: Option<String>,
    /// Vite's `--mode`; unset is `development`.
    pub mode: Option<String>,
    /// Compile modules on demand instead of crawling the graph at boot.
    pub lazy: bool,
    /// Tag JSX elements with their source, as `oj dev --source-tags`.
    pub source_tags: bool,
}

/// Where the server is, as the status reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase", tag = "state")]
pub enum State {
    Stopped,
    Starting,
    Running,
    /// The server asked for a restart and is coming back on the same root.
    Restarting,
    Failed,
}

struct Running {
    /// The server's own runtime: the router, the watcher's async side, HMR.
    runtime: tokio::runtime::Runtime,
    /// rolldown's, sized like its npm binding's (see `oj_server::rolldown_runtime`).
    rolldown: tokio::runtime::Runtime,
    built: Arc<oj_server::BuiltApp>,
    port: u16,
    serve: tokio::task::JoinHandle<anyhow::Result<()>>,
}

#[derive(Default)]
struct Inner {
    state: Option<State>,
    running: Option<Running>,
    /// The root the host named, canonical: what a restart comes back on.
    root: Option<PathBuf>,
    options: StartOptions,
    error: Option<String>,
    /// Counts starts, restarts included: a host polling the status sees a
    /// restart that came and went between two polls.
    generation: u64,
    /// Moves on every stop the host asks for: a start or a restart that
    /// began before it gives up instead of bringing a server back.
    stop_epoch: u64,
    /// The last restart's reason, for the status.
    restart_reason: Option<String>,
    /// Changes told while a server was starting or coming back, replayed to
    /// it once it serves: its boot read the disk as it was, and a write that
    /// landed between that read and the watcher's start is nobody else's.
    told_while_starting: Vec<FileChanges>,
}

static INNER: Mutex<Inner> = Mutex::new(Inner {
    state: None,
    running: None,
    root: None,
    options: StartOptions {
        port: 0,
        host: None,
        mode: None,
        lazy: false,
        source_tags: false,
    },
    error: None,
    generation: 0,
    stop_epoch: 0,
    restart_reason: None,
    told_while_starting: Vec::new(),
});

fn inner() -> std::sync::MutexGuard<'static, Inner> {
    INNER.lock().unwrap_or_else(|e| e.into_inner())
}

/// What `oj`'s main does once before anything runs, here on the first start:
/// the env snapshot every reader uses, the panic hook that reports instead
/// of aborting, the launch directory a restart resolves paths from, the
/// restart hook that keeps a restart in this process, and room for the file
/// descriptors a watcher takes on a platform that gives a process few.
fn init_process() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        oj_env::init();
        oj_diag::install_panic_hook();
        oj_server::capture_startup_cwd();
        oj_server::set_restart_hook(restart_hook);
        raise_fd_limit();
    });
}

/// kqueue (iOS) holds one descriptor per watched file, and the default soft
/// limit there is 256: take the hard limit, as `oj dev` does on its platforms.
#[cfg(unix)]
fn raise_fd_limit() {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit/setrlimit with a valid pointer to an owned rlimit.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) == 0
            && limits.rlim_cur < limits.rlim_max
        {
            limits.rlim_cur = limits.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limits);
        }
    }
}

#[cfg(not(unix))]
fn raise_fd_limit() {}

/// Starts the server on `root`; the port it listens on.
pub fn start(root: &Path, options: StartOptions) -> anyhow::Result<u16> {
    init_process();
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(err) => {
            let mut inner = inner();
            let err =
                anyhow::Error::from(err).context(format!("app root not found: {}", root.display()));
            if inner.running.is_none() && inner.state != Some(State::Starting) {
                inner.state = Some(State::Failed);
                inner.error = Some(format!("{err:#}"));
            }
            return Err(err);
        }
    };
    let epoch = {
        let mut inner = inner();
        if let Some(running) = &inner.running {
            anyhow::bail!(
                "a server is already running on port {} (stop it first)",
                running.port
            );
        }
        if inner.state == Some(State::Starting) {
            anyhow::bail!("a server is already starting");
        }
        inner.state = Some(State::Starting);
        inner.error = None;
        inner.root = Some(root.clone());
        inner.options = options.clone();
        inner.told_while_starting.clear();
        inner.stop_epoch
    };
    // The build runs on a stack as deep as `oj dev`'s: the host's thread may
    // be a small one. A panic in it fails this start instead of leaving the
    // state at "starting" for good.
    let booted = std::thread::Builder::new()
        .name("oj-mobile-boot".into())
        .stack_size(oj_compiler::COMPILE_STACK_SIZE)
        .spawn({
            let root = root.clone();
            let options = options.clone();
            move || boot(&root, &options)
        })
        .context("spawn the boot thread")
        .and_then(|thread| {
            thread
                .join()
                .map_err(|panic| anyhow::anyhow!("the boot panicked: {}", panic_text(&panic)))
        })
        .and_then(|result| result);
    match booted {
        Ok(running) => {
            let port = running.port;
            let told = {
                let mut inner = inner();
                if inner.stop_epoch != epoch {
                    // The host stopped meanwhile: what came up goes again.
                    inner.state = Some(State::Stopped);
                    drop(inner);
                    shut_down(running);
                    anyhow::bail!("stopped while starting");
                }
                inner.running = Some(running);
                inner.state = Some(State::Running);
                inner.generation += 1;
                std::mem::take(&mut inner.told_while_starting)
            };
            for changes in &told {
                let _ = files_changed(changes);
            }
            Ok(port)
        }
        Err(err) => {
            let mut inner = inner();
            inner.state = Some(State::Failed);
            inner.error = Some(format!("{err:#}"));
            Err(err)
        }
    }
}

fn panic_text(panic: &Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".to_string())
}

fn boot(root: &Path, options: &StartOptions) -> anyhow::Result<Running> {
    let rolldown = oj_server::rolldown_runtime::build().context("rolldown runtime")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("oj-mobile")
        .thread_stack_size(oj_compiler::COMPILE_STACK_SIZE)
        .build()
        .context("server runtime")?;
    let dev = oj_server::DevServer {
        root: root.to_path_buf(),
        port: (options.port != 0).then_some(options.port),
        host: options.host.clone(),
        config: None,
        source_tags: options.source_tags,
        lazy: options.lazy,
        typecheck: false,
        // A tool on the machine, which a phone has none of.
        viewer_bridge: false,
        forward_console_log: None,
        mode: options.mode.clone(),
        runtime_env: None,
        // The project's uploaded assets are served by whoever serves the
        // project on the network; on the device they are files like any other.
        preview_assets: None,
        rolldown: rolldown.handle().clone(),
    };
    let (built, port, serve) = runtime.block_on(async move {
        let built = dev.build_app().await?;
        let (listener, port) = built.bind_listener().await?;
        let serve = tokio::spawn(built.serve_owned(listener, built.router.clone()));
        anyhow::Ok((Arc::new(built), port, serve))
    })?;
    Ok(Running {
        runtime,
        rolldown,
        built,
        port,
        serve,
    })
}

/// Stops the server, if one runs, and returns once it is gone. A start or a
/// restart under way gives up instead of bringing one back.
pub fn stop() -> anyhow::Result<()> {
    stop_as(true);
    Ok(())
}

/// `host`: the host asked, so nothing comes back; a restart's own stop keeps
/// the state at restarting and the epoch where it is.
fn stop_as(host: bool) {
    let running = {
        let mut inner = inner();
        if host {
            inner.stop_epoch += 1;
            inner.state = Some(State::Stopped);
            inner.told_while_starting.clear();
        }
        inner.running.take()
    };
    if let Some(running) = running {
        shut_down(running);
    }
}

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

fn shut_down(running: Running) {
    let Running {
        runtime,
        rolldown,
        built,
        serve,
        ..
    } = running;
    // The watcher first: its thread owns the notify watchers and a hold on
    // the server's state. It is never the thread a restart parks (the
    // restarter runs its check and the hook on a thread of its own), so the
    // close is acked; were it not, the close gives up after 10 s.
    built.close_watcher();
    // Vite's server.close() for the plugins, then the host's engine.
    if let Some(host) = &built.plugin_host {
        let closing = Arc::clone(host);
        let _ = runtime.block_on(async move {
            tokio::time::timeout(SHUTDOWN_GRACE, oj_server::close_plugins(&closing)).await
        });
        host.shutdown();
    }
    serve.abort();
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    rolldown.shutdown_timeout(SHUTDOWN_GRACE);
    drop(built);
}

/// The server asked for a restart: `oj dev` would exec itself here. The
/// restarter calls it on a check thread of its own and expects never to
/// return, so the stop and the start run on another thread and this one
/// parks for good. A restart for a root that is no longer the one served (a
/// check that outlived its server) only parks.
fn restart_hook(root: &Path, reason: &str) -> ! {
    let (ours, epoch) = {
        let mut inner = inner();
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let ours = inner.running.is_some()
            && inner
                .root
                .as_deref()
                .is_some_and(|served| served == root || served == canonical);
        if ours {
            inner.state = Some(State::Restarting);
            inner.restart_reason = Some(reason.to_string());
        }
        (ours, inner.stop_epoch)
    };
    if ours {
        eprintln!("oj: {reason}; restarting the embedded dev server");
        std::thread::Builder::new()
            .name("oj-mobile-restart".into())
            .spawn(move || restart(epoch))
            .expect("spawn the restart thread");
    }
    loop {
        std::thread::park();
    }
}

fn restart(epoch: u64) {
    let (root, mut options, port) = {
        let inner = inner();
        (
            inner.root.clone(),
            inner.options.clone(),
            inner.running.as_ref().map_or(0, |r| r.port),
        )
    };
    stop_as(false);
    let Some(root) = root else {
        return;
    };
    {
        let mut inner = inner();
        if inner.stop_epoch != epoch || inner.state != Some(State::Restarting) {
            // The host stopped meanwhile: it stays stopped.
            return;
        }
        // The start below takes it from here; told changes keep queuing.
        inner.state = Some(State::Stopped);
    }
    // The port the server had: a page connected to it reconnects there.
    if options.port == 0 {
        options.port = port;
    }
    if let Err(err) = start(&root, options) {
        eprintln!("oj: restart failed: {err:#}");
    }
}

/// Tells the running server of files the host changed itself. A server
/// starting or coming back takes them once it serves.
pub fn files_changed(changes: &FileChanges) -> anyhow::Result<()> {
    let mut inner = inner();
    match &inner.running {
        Some(running) => running.built.notify_changed(changes),
        None if matches!(inner.state, Some(State::Starting | State::Restarting)) => {
            inner.told_while_starting.push(changes.clone());
        }
        None => anyhow::bail!("no server is running"),
    }
    Ok(())
}

/// The status as JSON: `state`, and with it `port`, `root`, `generation`,
/// `version`, the last `error` and the last restart's `reason`.
pub fn status() -> serde_json::Value {
    let inner = inner();
    let state = inner.state.clone().unwrap_or(State::Stopped);
    let mut value = serde_json::to_value(&state).unwrap_or_default();
    let object = value.as_object_mut().expect("the state is an object");
    object.insert("version".into(), env!("CARGO_PKG_VERSION").into());
    object.insert("generation".into(), inner.generation.into());
    if let Some(port) = inner.running.as_ref().map(|r| r.port) {
        object.insert("port".into(), port.into());
    }
    if let Some(root) = &inner.root {
        object.insert("root".into(), root.to_string_lossy().into_owned().into());
    }
    if let Some(error) = &inner.error {
        object.insert("error".into(), error.clone().into());
    }
    if let Some(reason) = &inner.restart_reason {
        object.insert("restartReason".into(), reason.clone().into());
    }
    value
}
