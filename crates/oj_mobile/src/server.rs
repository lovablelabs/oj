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
    root: Option<PathBuf>,
    options: StartOptions,
    error: Option<String>,
    /// Counts starts, restarts included: a host polling the status sees a
    /// restart that came and went between two polls.
    generation: u64,
    /// The last restart's reason, for the status.
    restart_reason: Option<String>,
    /// The watcher thread asked for the restart under way and sits parked in
    /// the hook, so closing the watcher would wait for an ack that never comes.
    restart_from_hook: bool,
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
    restart_reason: None,
    restart_from_hook: false,
});

fn inner() -> std::sync::MutexGuard<'static, Inner> {
    INNER.lock().unwrap_or_else(|e| e.into_inner())
}

/// What `oj`'s main does once before anything runs, here on the first start:
/// the env snapshot every reader uses, the panic hook that reports instead
/// of aborting, the launch directory a restart resolves paths from, and the
/// restart hook that keeps a restart in this process.
fn init_process() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        oj_env::init();
        oj_diag::install_panic_hook();
        oj_server::capture_startup_cwd();
        oj_server::set_restart_hook(restart_hook);
    });
}

/// Starts the server on `root`; the port it listens on.
pub fn start(root: &Path, options: StartOptions) -> anyhow::Result<u16> {
    init_process();
    {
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
        inner.root = Some(root.to_path_buf());
        inner.options = options.clone();
    }
    match boot(root, &options) {
        Ok(running) => {
            let port = running.port;
            let mut inner = inner();
            inner.running = Some(running);
            inner.state = Some(State::Running);
            inner.generation += 1;
            inner.restart_from_hook = false;
            Ok(port)
        }
        Err(err) => {
            let mut inner = inner();
            inner.state = Some(State::Failed);
            inner.error = Some(format!("{err:#}"));
            inner.restart_from_hook = false;
            Err(err)
        }
    }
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

/// Stops the server, if one runs, and returns once it is gone.
pub fn stop() -> anyhow::Result<()> {
    let (running, from_hook) = {
        let mut inner = inner();
        let running = inner.running.take();
        let from_hook = std::mem::take(&mut inner.restart_from_hook);
        if inner.state != Some(State::Restarting) {
            inner.state = Some(State::Stopped);
        }
        (running, from_hook)
    };
    if let Some(running) = running {
        shut_down(running, from_hook);
    }
    Ok(())
}

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

fn shut_down(running: Running, watcher_parked: bool) {
    let Running {
        runtime,
        rolldown,
        built,
        serve,
        ..
    } = running;
    // The watcher thread that asked for a restart is parked in the hook for
    // good: it cannot ack a close, so none is asked of it.
    if !watcher_parked {
        built.close_watcher();
    }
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
/// caller is the watcher thread (a config file changed) or a plugin's
/// `server.restart()`; either way it expects never to return, so the stop
/// and the start run on a thread of their own and this one parks for good.
fn restart_hook(_root: &Path, reason: &str) -> ! {
    {
        let mut inner = inner();
        inner.state = Some(State::Restarting);
        inner.restart_reason = Some(reason.to_string());
        inner.restart_from_hook = true;
    }
    eprintln!("oj: {reason}; restarting the embedded dev server");
    std::thread::Builder::new()
        .name("oj-mobile-restart".into())
        .spawn(restart)
        .expect("spawn the restart thread");
    loop {
        std::thread::park();
    }
}

fn restart() {
    let (root, mut options, port) = {
        let inner = inner();
        (
            inner.root.clone(),
            inner.options.clone(),
            inner.running.as_ref().map_or(0, |r| r.port),
        )
    };
    let _ = stop();
    let Some(root) = root else {
        return;
    };
    // The port the server had: a page connected to it reconnects there.
    if options.port == 0 {
        options.port = port;
    }
    if let Err(err) = start(&root, options) {
        eprintln!("oj: restart failed: {err:#}");
    }
}

/// Tells the running server of files the host changed itself.
pub fn files_changed(changes: &FileChanges) -> anyhow::Result<()> {
    let inner = inner();
    match &inner.running {
        Some(running) => running.built.notify_changed(changes),
        // A server starting or coming back reads the disk as it is, these
        // changes included: nothing to tell, and the restart is often what a
        // config file the platform's watcher saw first set off.
        None if matches!(inner.state, Some(State::Starting | State::Restarting)) => {}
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
