use super::*;
use std::borrow::Cow;

pub(crate) async fn ws_upgrade(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    if let Some(resp) = state.host_policy.reject_ws_origin(&headers) {
        return resp;
    }
    if ws_token_rejected(state.ws_token_check, &state.ws_token, &headers, uri.query()) {
        return (
            StatusCode::UNAUTHORIZED,
            "oj: websocket token missing or invalid",
        )
            .into_response();
    }
    // A worker running the dev client dials with `scope=worker`: no page to
    // ask about, so no viewer (viewer bridge).
    let worker = uri
        .query()
        .is_some_and(|q| q.split('&').any(|kv| kv == "scope=worker"));
    hmr_socket(upgrade, state, false, !worker)
}

pub(crate) fn vite_ws_subprotocol(h: &HeaderMap) -> Option<&'static str> {
    let is_ws = h
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if !is_ws {
        return None;
    }
    let raw = h.get(header::SEC_WEBSOCKET_PROTOCOL)?.to_str().ok()?;
    raw.split(',').map(|p| p.trim()).find_map(|p| match p {
        "vite-hmr" => Some("vite-hmr"),
        "vite-ping" => Some("vite-ping"),
        _ => None,
    })
}

pub(crate) async fn vite_hmr_upgrade(
    State(state): State<Arc<ServerState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(proto) = vite_ws_subprotocol(req.headers()) else {
        return next.run(req).await;
    };
    if let Some(resp) = state.host_policy.reject_ws_origin(req.headers()) {
        return resp;
    }
    if proto != "vite-ping"
        && ws_token_rejected(
            state.ws_token_check,
            &state.ws_token,
            req.headers(),
            req.uri().query(),
        )
    {
        return (
            StatusCode::UNAUTHORIZED,
            "oj: websocket token missing or invalid",
        )
            .into_response();
    }
    let (mut parts, body) = req.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(upgrade) if proto == "vite-ping" => {
            upgrade
                .protocols(["vite-ping"])
                .on_upgrade(|mut socket| async move {
                    let _ = socket.send(Message::Close(None)).await;
                })
        }
        Ok(upgrade) => hmr_socket(upgrade, state, true, false),
        Err(_) => {
            next.run(axum::extract::Request::from_parts(parts, body))
                .await
        }
    }
}

/// The keepalive frame oj's Vite-protocol socket sends each [`hmr_ping`]
/// interval: Vite's own `ping` payload, which every client of it ignores
/// (Vite's: `case "ping": break`; oj's client.js: no handler). It carries no
/// meaning; a client watching the socket counts on hearing something, as the
/// editor's socket to this one can, and idle-timeout proxies see traffic.
pub const VITE_PING_FRAME: &str = r#"{"type":"ping"}"#;

/// The keepalive interval's default, Socket.IO's order (25s ping, 20s grace).
pub const DEFAULT_HMR_PING: std::time::Duration = std::time::Duration::from_secs(15);

/// The keepalive interval `OJ_HMR_PING_MS` asks for: unset is the default,
/// `0` none.
pub fn hmr_ping(ms: Option<u64>) -> Option<std::time::Duration> {
    match ms {
        None => Some(DEFAULT_HMR_PING),
        Some(0) => None,
        // A day at most: a longer interval is the same as none for a dev
        // session, and keeps every deadline far from overflowing.
        Some(ms) => Some(std::time::Duration::from_millis(ms.min(MAX_HMR_PING_MS))),
    }
}

/// The longest keepalive interval [`hmr_ping`] takes, in ms (a day).
const MAX_HMR_PING_MS: u64 = 24 * 60 * 60 * 1000;

/// How long either end of a socket that pings waits, hearing nothing, before
/// it presumes the other end gone: two missed pings and a grace of up to
/// 10s. Start dev's live-reload.js computes the same (`deadMs`).
pub fn silent_deadline(ping: std::time::Duration) -> std::time::Duration {
    ping * 2 + ping.min(std::time::Duration::from_secs(10))
}

/// `ping` as stored on the server state: milliseconds, 0 for none.
pub(crate) fn ping_millis(ping: Option<std::time::Duration>) -> u64 {
    ping.map_or(0, |p| {
        u64::try_from(p.as_millis()).unwrap_or(u64::MAX).max(1)
    })
}

/// Sends `message` on a dev server socket, giving up after `limit`: a peer
/// that has not read for that long (its end gone, the send buffer full) is
/// as dead as one that stopped answering, and a send stuck on it would hold
/// the socket's whole loop, its deadline check included. No limit waits as
/// long as it takes.
pub async fn send_within(
    socket: &mut axum::extract::ws::WebSocket,
    message: Message,
    limit: Option<std::time::Duration>,
) -> bool {
    let send = socket.send(message);
    match limit {
        Some(limit) => matches!(tokio::time::timeout(limit, send).await, Ok(Ok(()))),
        None => send.await.is_ok(),
    }
}

/// A tick every `ping`, the first one interval in, or never; a stalled send
/// delays the next tick instead of bursting the missed ones.
pub fn ping_ticks(ping: Option<std::time::Duration>) -> Option<tokio::time::Interval> {
    ping.map(|every| {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticks
    })
}

/// The next tick of [`ping_ticks`], or never.
pub async fn ping_due(ticks: &mut Option<tokio::time::Interval>) {
    match ticks.as_mut() {
        Some(ticks) => {
            ticks.tick().await;
        }
        None => std::future::pending().await,
    }
}

pub(crate) fn hmr_socket(
    upgrade: WebSocketUpgrade,
    state: Arc<ServerState>,
    vite: bool,
    page: bool,
) -> Response {
    let upgrade = if vite {
        upgrade.protocols(["vite-hmr"])
    } else {
        upgrade
    };
    upgrade.on_upgrade(move |mut socket| async move {
        let mut rx = state.reload_tx.subscribe();
        // A page running the dev client is a viewer; a tool on Vite's channel
        // or a worker is not.
        let viewer = if vite || !page {
            None
        } else {
            state.viewer_bridge.as_ref().map(ViewerBridge::connect)
        };
        if vite {
            let connected = serde_json::json!({ "type": "connected" }).to_string();
            let _ = socket.send(Message::Text(connected.into())).await;
        }
        // Vite's ws server emits "connection" per accepted client; plugins that
        // push initial state from `server.ws.on("connection")` need the event.
        if let Some(host) = state.plugins.clone() {
            tokio::spawn(async move {
                let _ = host.ws_connection().await;
            });
        }
        let buffered = state.buffered_frame.lock().unwrap().take();
        if let Some(frame) = buffered {
            if let Some(viewer) = &viewer {
                if is_full_reload_frame(&frame) {
                    viewer.reloading();
                }
            }
            let _ = socket.send(Message::Text(frame.into())).await;
        }
        if state.hmr_gate.is_some() {
            let mode = serde_json::json!({
                "type": "custom",
                "event": "lovable:dev-server-mode",
                "data": { "mode": "classic" },
            })
            .to_string();
            let _ = socket.send(Message::Text(mode.into())).await;
            let boot = boot_progress_frame(0, state.preload_snapshot.len(), Some(0));
            let _ = socket.send(Message::Text(boot.into())).await;
        }
        // Each tick sends the protocol's ping, which a browser answers by
        // itself (whatever its page's scripts are doing), and Vite's text
        // ping for a client watching the socket. A client end silent for the
        // deadline is gone, and a send it has not read for as long would
        // hold this loop: either closes the socket.
        let ms = state.hmr_ping_ms.load(std::sync::atomic::Ordering::SeqCst);
        let ping = (ms > 0).then(|| std::time::Duration::from_millis(ms));
        let deadline = ping.map(silent_deadline);
        let mut heard = tokio::time::Instant::now();
        let mut ticks = ping_ticks(ping);
        // The receiver lagged: the frames it skipped may hold a batch's done.
        // The state is sent once the retained frames, all older than it, are
        // through, so it is not followed by an open frame it supersedes.
        let mut lagged = false;
        loop {
            tokio::select! {
                () = ping_due(&mut ticks) => {
                    if deadline.is_some_and(|d| heard.elapsed() > d) {
                        let close = Message::Close(Some(axum::extract::ws::CloseFrame {
                            code: axum::extract::ws::close_code::NORMAL,
                            reason: "oj: ping timeout".into(),
                        }));
                        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), socket.send(close)).await;
                        break;
                    }
                    if !send_within(&mut socket, Message::Ping(Default::default()), deadline).await
                        || !send_within(&mut socket, Message::Text(VITE_PING_FRAME.into()), deadline).await
                    {
                        break;
                    }
                },
                msg = rx.recv() => match msg {
                    Ok(text) => {
                        // A page told to reload: the bridge waits for it to be back.
                        if let Some(viewer) = &viewer {
                            if is_full_reload_frame(&text) {
                                viewer.reloading();
                            }
                        }
                        if !send_within(&mut socket, Message::Text(text.into()), deadline).await {
                            break;
                        }
                        if lagged && rx.is_empty() {
                            lagged = false;
                            if let Some(frame) = state.update_progress.latest() {
                                if !send_within(&mut socket, Message::Text(frame.into()), deadline).await {
                                    break;
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => lagged = true,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                incoming = socket.recv() => {
                    // Any frame from the client's end shows it alive, the
                    // browser's pong to the protocol ping included.
                    if matches!(incoming, Some(Ok(_))) {
                        heard = tokio::time::Instant::now();
                    }
                    match incoming {
                        None | Some(Err(_)) => break,
                        Some(Ok(Message::Text(text))) => handle_client_message(&state, &text, viewer.as_ref()),
                        Some(Ok(_)) => {}
                    }
                },
            }
        }
    })
}

/// Host-driven invalidateModule/restart. Invalidation drops compiled output and,
/// for an app file, propagates HMR like an edit; a virtual id only loses its cache (Vite parity).
pub(crate) async fn handle_plugin_server_event(state: &Arc<ServerState>, ev: &serde_json::Value) {
    // Another environment's graph (Vite: ssr's own moduleGraph) never reaches
    // the browser's: oj's SSR compiles are not cached (each request runs the
    // pipeline), so its invalidation has nothing of the client's to drop.
    let environment = ev.get("environment").and_then(|e| e.as_str());
    if environment.is_some_and(|e| e != "client") {
        return;
    }
    match ev.get("action").and_then(|a| a.as_str()) {
        Some("restart") => {
            crate::log_info!("hmr", "plugin requested server.restart()");
            state.restarter.request("plugin requested server.restart()");
        }
        // A plugin's `server.watcher.add`: chokidar watches the file.
        Some("watch") => {
            for file in ev
                .get("files")
                .and_then(|f| f.as_array())
                .into_iter()
                .flatten()
            {
                if let Some(file) = file.as_str() {
                    crate::watch::ensure_watched_file(state, Path::new(file));
                }
            }
        }
        Some("invalidateAll") => {
            state.mtime_keys.lock().unwrap().clear();
            state.memory.lock().unwrap().clear();
            state.css_post.lock().unwrap().clear();
            let _ = state
                .reload_tx
                .send(full_reload_frame("plugin invalidateAll", None, None));
        }
        Some("invalidate") => {
            let Some(id) = ev.get("id").and_then(|i| i.as_str()) else {
                return;
            };
            let clean = id.split('?').next().unwrap_or(id);
            let path = Path::new(clean);
            let url = if path.is_absolute() && path.starts_with(&state.root) {
                url_of(&state.root, path)
            } else if clean.starts_with('/') {
                clean.to_string()
            } else {
                return;
            };
            for_url_variants(&url, |url| {
                state.mtime_keys.lock().unwrap().remove(url);
                state.memory.lock().unwrap().remove(url);
            });
            if path.is_file() && state.graph.lock().unwrap().contains(Path::new(&url)) {
                for message in decide(state, &[path.to_path_buf()], &Default::default()).await {
                    let _ = state.reload_tx.send(message);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn handle_client_message(state: &Arc<ServerState>, text: &str, viewer: Option<&Viewer>) {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    if msg["type"] == "custom" && msg["event"] == viewer_bridge::EXECUTE_RESULT_EVENT {
        // One page's answer to the bridge: never re-broadcast, never a plugin's.
        if let (Some(bridge), Some(viewer)) = (&state.viewer_bridge, viewer) {
            bridge.record(viewer, &msg["data"]);
        }
        return;
    }
    // A snippet is the bridge's to send: a page (or a worker) that sends the
    // event itself runs nothing in the other pages.
    if msg["type"] == "custom" && msg["event"] == viewer_bridge::EXECUTE_EVENT {
        return;
    }
    // Vite's client sends `import.meta.hot.invalidate()` as the custom event
    // `vite:invalidate` (`{path, message, firstInvalidatedBy}`).
    if msg["type"] == "custom" && msg["event"] == "vite:invalidate" {
        let body = &msg["data"];
        let Some(path) = body["path"].as_str() else {
            return;
        };
        let first_invalidated_by = body["firstInvalidatedBy"].as_str();
        let reply = {
            // The importers' update carries the invalidated module's own
            // stamp, as Vite's handler hands `mod.lastHMRTimestamp` to
            // updateModules: it continues the update that touched the module.
            let (timestamp, dirty, targets) = {
                let mut graph = state.graph.lock().unwrap();
                // Only a self-accepting module an update touched, once per update
                // (Vite's lastHMRInvalidationReceived); importers are stamped too.
                let Some((timestamp, dirty)) = graph.accept_invalidation(Path::new(path)) else {
                    crate::log_info!("hmr", "invalidate {path} ignored (no pending update)");
                    return;
                };
                (
                    timestamp,
                    dirty,
                    graph.update_targets_from_importers(Path::new(path)),
                )
            };
            {
                let mut keys = state.mtime_keys.lock().unwrap();
                for d in &dirty {
                    for_url_variants(&d.to_string_lossy(), |url| {
                        keys.remove(url);
                    });
                }
            }
            match targets {
                // The chain came back to the module that started it: no importer
                // can hot update it, so reload (Vite's 'circular import invalidate').
                Ok(targets)
                    if first_invalidated_by.is_some_and(|first| {
                        targets
                            .iter()
                            .any(|t| t.accepted.display().to_string() == first)
                    }) =>
                {
                    let reason = "circular import invalidate";
                    crate::log_info!("hmr", "invalidate {path} -> full-reload ({reason})");
                    full_reload_frame(reason, None, None)
                }
                Ok(targets) => {
                    let boundaries: Vec<&Path> =
                        targets.iter().map(|t| t.boundary.as_path()).collect();
                    crate::log_info!("hmr", "invalidate {path} -> update {boundaries:?}");
                    let first = first_invalidated_by.unwrap_or(path);
                    let updates: Vec<_> = targets
                        .iter()
                        .map(|t| update_entry_for(t, timestamp, Some(first)))
                        .collect();
                    update_frame(updates)
                }
                Err(reason) => {
                    crate::log_info!("hmr", "invalidate {path} -> full-reload ({reason})");
                    full_reload_frame(&reason, None, None)
                }
            }
        };
        let _ = state.reload_tx.send(reply);
    } else if msg["type"] == "custom" && msg["event"] == "vite:forward-console" {
        // One page's console, not app state: handled server-side (logged and
        // recorded) and offered to plugins, never re-broadcast to other clients.
        ingest_forward_console(state, &msg["data"], viewer);
        forward_custom_to_host(state, &msg);
    } else if msg["type"] == "custom" && msg["event"] == "oj:hmr-result" {
        ingest_hmr_result(&msg["data"]);
        forward_custom_to_host(state, &msg);
    } else if msg["type"] == "custom" && msg["event"].is_string() {
        let _ = state.reload_tx.send(
            serde_json::json!({
                "type": "custom",
                "event": msg["event"],
                "data": msg["data"],
            })
            .to_string(),
        );
        forward_custom_to_host(state, &msg);
    }
}

/// Hand a client custom event to the plugin host's `server.ws` listeners.
fn forward_custom_to_host(state: &Arc<ServerState>, msg: &serde_json::Value) {
    if let Some(host) = state.plugins.clone() {
        let event = msg["event"].as_str().unwrap_or_default().to_string();
        let data = msg["data"].to_string();
        tokio::spawn(async move {
            let _ = host.ws_message(&event, &data).await;
        });
    }
}

/// Hot-context/Fast Refresh id: the url minus oj's `t=<timestamp>`, other query kept.
/// Must match the clean path in update messages or accepts never fire (Vite removeTimestampQuery).
pub(crate) fn strip_hmr_timestamp(url: &str) -> Cow<'_, str> {
    without_query_params(url, is_hmr_timestamp)
}

/// Whether a query parameter is oj's HMR buster. The timestamp is exactly
/// 13 digits (now_millis); match only that, as Vite's `timestampRE` does, so
/// a user's own `t=` query is never stripped.
pub(crate) fn is_hmr_timestamp(kv: &str) -> bool {
    kv.starts_with("t=") && kv.len() == 15 && kv[2..].bytes().all(|b| b.is_ascii_digit())
}

/// `url` minus the query parameters `drop` names: the url itself when it
/// carries none of them (most requests), its path when nothing else is
/// left, else one new string.
pub(crate) fn without_query_params(url: &str, drop: impl Fn(&str) -> bool) -> Cow<'_, str> {
    let Some((base, query)) = url.split_once('?') else {
        return Cow::Borrowed(url);
    };
    if !query.split('&').any(&drop) {
        return Cow::Borrowed(url);
    }
    let mut kept = query.split('&').filter(|kv| !drop(kv));
    let Some(first) = kept.next() else {
        return Cow::Borrowed(base);
    };
    let mut out = String::with_capacity(url.len());
    out.push_str(base);
    out.push('?');
    out.push_str(first);
    for kv in kept {
        out.push('&');
        out.push_str(kv);
    }
    Cow::Owned(out)
}

/// `base?query` minus the query parameters `drop` names, as one string.
pub(crate) fn joined_without_query_params(
    base: &str,
    query: &str,
    drop: impl Fn(&str) -> bool,
) -> String {
    let mut joined = format!("{base}?{query}");
    // Borrowed is the joined string itself, or its path once the whole
    // query is dropped: a prefix either way.
    let kept = match without_query_params(&joined, drop) {
        Cow::Owned(stripped) => return stripped,
        Cow::Borrowed(kept) => kept.len(),
    };
    joined.truncate(kept);
    joined
}

/// The HMR clock: the time in milliseconds, strictly increasing across
/// calls as Vite's `monotonicDateNow` is (its `handleHMRUpdate` takes one
/// value per change). The compile key of an importer folds in the newest
/// stamp among its imports: two updates in one millisecond (two files of
/// one batch) would share a stamp, and an importer compiled between them
/// would be served again for the second with the first's urls baked in.
/// The Start dev server stamps the editor's `update` frames with it too
/// (`start_hot::EditorUpdate`), as they go out.
pub fn hmr_now() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    use std::sync::atomic::Ordering::Relaxed;
    let now = now_millis() as u64;
    let mut last = LAST.load(Relaxed);
    loop {
        let next = if now > last { now } else { last + 1 };
        match LAST.compare_exchange_weak(last, next, Relaxed, Relaxed) {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

/// Append the HMR timestamp to a served module url, as Vite's importAnalysis does for
/// a dep with a `lastHMRTimestamp`: JS-served modules and asset URL modules, never oj's own urls.
pub(crate) fn stamp_import_url(root: &Path, url: &str, timestamp: u64) -> String {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    if timestamp == 0 || crate::is_dev_server_path(path) || !url.starts_with('/') {
        return url.to_string();
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if !COMPILABLE.contains(&ext)
        && ext != "json"
        && !is_style_ext(ext)
        && !is_asset_ext(ext)
        && !oj_compiler::assets::is_included_asset(root, path)
    {
        return url.to_string();
    }
    if query.split('&').any(|kv| kv.starts_with("t=")) {
        return url.to_string();
    }
    if query.is_empty() {
        format!("{path}?t={timestamp}")
    } else {
        format!("{url}&t={timestamp}")
    }
}

/// [`stamp_import_url`] for an import a served module makes: a file of an
/// extension oj does not compile is a module too when a plugin claims it
/// (`serve_file` routes its request through the plugin pipeline), so its
/// importer must name its new version as it names any stamped module's.
pub(crate) fn stamp_module_import(state: &ServerState, url: &str, timestamp: u64) -> String {
    let stamped = stamp_import_url(&state.root, url, timestamp);
    if stamped != url || timestamp == 0 || !plugin_claims_url(state, url) {
        return stamped;
    }
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    if query.split('&').any(|kv| kv.starts_with("t=")) {
        return url.to_string();
    }
    if query.is_empty() {
        format!("{path}?t={timestamp}")
    } else {
        format!("{url}&t={timestamp}")
    }
}

/// `ctx_predefined`: the body already carries the hot-context banner; the glue must
/// then REUSE `import.meta.hot`, never re-import: a second createHotContext import in one module scope is a SyntaxError.
pub(crate) fn hot_glue(
    url: &str,
    query: Option<&str>,
    is_boundary: bool,
    ctx_predefined: bool,
    paths: &OjPublicPaths,
) -> String {
    if !is_boundary {
        return String::new();
    }
    // The self-import must name exactly the served url (keeping `t=` so the browser dedupes)
    // and never re-append a query the url already has: per-edit re-appends grew the url until hyper answered 414.
    let self_specifier = match query {
        Some(q) if !q.is_empty() && !url.contains('?') => format!("{url}?{q}"),
        _ => url.to_string(),
    };
    let id = strip_hmr_timestamp(&self_specifier);
    let ctx = if ctx_predefined {
        String::new()
    } else {
        format!(
            "import {{ createHotContext as __oj_createHotContext }} from {client:?};\nimport.meta.hot ??= __oj_createHotContext({id:?});\n",
            client = paths.client,
        )
    };
    let runtime = &paths.refresh_runtime;
    // The preamble check is Vite's refresh wrapper's: only `$RefreshReg$`,
    // which every preamble sets (oj's, Start's, plugin-react's documented one).
    format!(
        r#"
{ctx}import * as RefreshRuntime from {runtime:?};
const inWebWorker = typeof WorkerGlobalScope !== "undefined" && self instanceof WorkerGlobalScope;
import * as __oj_currentExports from {self_specifier:?};
if (import.meta.hot && !inWebWorker) {{
  if (!window.$RefreshReg$) {{
    throw new Error("oj: Fast Refresh preamble missing; was index.html served by oj?");
  }}
  const currentExports = __oj_currentExports;
  RefreshRuntime.registerExportsForReactRefresh({id:?}, currentExports);
  import.meta.hot.accept((nextExports) => {{
    if (!nextExports) return;
    const invalidateMessage = RefreshRuntime.validateRefreshBoundaryAndEnqueueUpdate({id:?}, currentExports, nextExports);
    if (invalidateMessage) import.meta.hot.invalidate(invalidateMessage);
  }});
}}
function $RefreshReg$(type, id) {{ return RefreshRuntime.register(type, {id:?} + " " + id); }}
function $RefreshSig$() {{ return RefreshRuntime.createSignatureFunctionForTransform(); }}
"#
    )
}

/// Broadcast a frame, or hold it for the next client when none is connected
/// yet: a page still booting has no socket open, so a frame it must see (an
/// error from its first module request, a reload from a dep re-optimization
/// that just outdated its URLs) waits in `buffered_frame` and is delivered
/// on connect (Vite's ws `bufferedError`, generalized).
pub(crate) fn send_or_buffer(state: &ServerState, frame: String) {
    if state.reload_tx.receiver_count() == 0 {
        *state.buffered_frame.lock().unwrap() = Some(frame);
    } else {
        let _ = state.reload_tx.send(frame);
    }
}

/// A Vite `ErrorPayload` frame for every connected client, or the next one.
/// Also the terminal line (Vite's "Internal server error") and diagnostics
/// record for every served compile/transform failure.
pub(crate) fn send_error(state: &ServerState, message: &str) {
    crate::log_error!("hmr", "internal server error: {message}");
    oj_diag::emit(
        oj_diag::Event::new(oj_diag::Kind::CompileError, message)
            .module(loc_captures(message).map(|c| c[1].to_string())),
    );
    send_or_buffer(state, error_frame(message));
}

/// The `file.ext:line[:col]` capture an error message carries, shared by the
/// overlay frame and the diagnostics record.
fn loc_captures(message: &str) -> Option<regex::Captures<'_>> {
    static LOC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = LOC.get_or_init(|| {
        regex::Regex::new(r"([^\s():]+\.[A-Za-z0-9]+):(\d+)(?::(\d+))?").expect("loc regex")
    });
    re.captures(message)
}

pub(crate) fn error_frame(message: &str) -> String {
    let mut err = serde_json::json!({ "message": message, "stack": "", "plugin": "oj" });
    if let Some(c) = loc_captures(message) {
        err["id"] = serde_json::Value::String(c[1].to_string());
        let line = c[2].parse::<u64>().unwrap_or(0);
        let column = c
            .get(3)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        err["loc"] = serde_json::json!({ "file": &c[1], "line": line, "column": column });
    }
    if let Some((_, frame)) = message.split_once('\n') {
        if !frame.trim().is_empty() {
            err["frame"] = serde_json::Value::String(frame.to_string());
        }
    }
    serde_json::json!({ "type": "error", "err": err }).to_string()
}

/// One entry of Vite's `UpdatePayload.updates`.
pub(crate) fn update_entry(kind: &str, path: &str, timestamp: u64) -> serde_json::Value {
    serde_json::json!({
        "type": kind,
        "path": path,
        "acceptedPath": path,
        "timestamp": timestamp,
    })
}

/// Vite's `UpdatePayload`.
fn update_frame(updates: Vec<serde_json::Value>) -> String {
    serde_json::json!({ "type": "update", "updates": updates }).to_string()
}

/// A boundary's url in an update: stylesheets are named by their `?import` wrapper.
fn boundary_url(p: &Path) -> String {
    let p = p.display().to_string();
    if is_style_url(&p) {
        format!("{p}?import")
    } else {
        p
    }
}

/// The `js-update` entry for a boundary: stylesheet boundaries are named by their
/// `?import` wrapper; carries `isWithinCircularImport` and `firstInvalidatedBy` like Vite's `Update`.
pub(crate) fn update_entry_for(
    target: &oj_graph::UpdateTarget,
    timestamp: u64,
    first_invalidated_by: Option<&str>,
) -> serde_json::Value {
    let mut entry = update_entry("js-update", &boundary_url(&target.boundary), timestamp);
    entry["acceptedPath"] = serde_json::Value::String(boundary_url(&target.accepted));
    if target.within_circular_import {
        entry["isWithinCircularImport"] = serde_json::Value::Bool(true);
    }
    if let Some(first) = first_invalidated_by {
        entry["firstInvalidatedBy"] = serde_json::Value::String(first.to_string());
    }
    entry
}

/// Vite's `FullReloadPayload`: `path` is the edited page or `*` for every page;
/// `triggeredBy` the absolute file. oj's `reason` feeds its own log and tooling.
pub(crate) fn full_reload_frame(
    reason: &str,
    page: Option<&str>,
    triggered_by: Option<&Path>,
) -> String {
    let mut frame = serde_json::json!({
        "type": "full-reload",
        "reason": reason,
        "path": page.unwrap_or("*"),
    });
    if let Some(file) = triggered_by {
        frame["triggeredBy"] = serde_json::Value::String(file.display().to_string());
    }
    frame.to_string()
}

pub(crate) fn svelte_hot_glue(url: &str, paths: &OjPublicPaths) -> String {
    format!(
        "\nimport {{ createHotContext as __oj_createHotContext }} from {client:?};\nimport.meta.hot = __oj_createHotContext({url:?});\n",
        client = paths.client,
    )
}

pub(crate) struct HmrGate {
    pub(crate) full_reload: bool,
    pub(crate) max_hold: Duration,
    pub(crate) inner: Mutex<GateInner>,
    /// A page reload the Start server is holding for the flush (the editor gate
    /// plugin's `heldReload`: one event, not a set of hot updates).
    pub(crate) held_reload: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
pub(crate) struct GateInner {
    pending: std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<String>>,
    /// The paths whose hold began with their creation: a batch reported the
    /// file as created, and nothing was pending for it. The pages were never
    /// brought to such a file, so one that is gone again before the flush is
    /// no change to them ([`HmrGate::drop_born_and_gone`]). A path already
    /// held when it is created again (deleted under the gate, then written
    /// back) is not one: the pages have the file it replaced.
    born: std::collections::BTreeSet<PathBuf>,
    /// The paths left out as come and gone since the last flush. An event
    /// for one can trail into a later batch (the rename that took the file
    /// away, reported after the batch that held its creation closed), where
    /// it names a path that is gone and was never reported as created.
    passed_through: std::collections::BTreeSet<PathBuf>,
    /// When the last flush ran. A flush covers every write made before it, so
    /// a hold arriving later for one of those writes is already released; the
    /// cap timer compares against the same instant to know whether its hold
    /// set was ever flushed.
    last_flush: Option<std::time::SystemTime>,
    /// When the cap timer of the current hold set was armed. A hold set can
    /// empty without a flush (its files went back to what the pages have),
    /// and the timer it armed must not release the next one early.
    armed: Option<std::time::SystemTime>,
    /// When the last flush that released nothing ran: see [`FLUSH_GRACE`].
    empty_flush_at: Option<std::time::Instant>,
}

/// How long after a flush that released nothing new writes pass the gate.
/// Such a flush can only have raced its own write (the write landed, or its
/// watcher event arrived, just after the POST): held, that write would wait
/// out the hold cap, minutes, for a flush the editor already sent. A flush
/// that released something opens no window, so the editor's next write is
/// held as always.
pub(crate) const FLUSH_GRACE: Duration = Duration::from_millis(500);

/// Whether a write at `now` lands in the grace window of an empty flush.
pub(crate) fn within_flush_grace(
    empty_flush_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    empty_flush_at.is_some_and(|at| now.saturating_duration_since(at) < FLUSH_GRACE)
}

pub(crate) fn gate_relevant(path: &Path) -> bool {
    !path.components().any(|c| {
        let c = c.as_os_str();
        c == "node_modules" || c == ".oj-cache" || c == "dist"
    })
}

impl HmrGate {
    /// `reload` arms the held page reload with the paths, inside the same
    /// lock: armed after `hold` returns, a flush racing the two steps would
    /// drain the paths yet leave the reload held, with nothing pending to make
    /// the cap timer fire and release it. `created` are the paths the batch
    /// saw come into existence (see [`GateInner::born`]).
    pub(crate) fn hold(
        &self,
        state: &Arc<ServerState>,
        paths: &[PathBuf],
        created: &std::collections::HashSet<PathBuf>,
        reload: bool,
    ) -> bool {
        let mut relevant: Vec<&PathBuf> = paths.iter().filter(|p| gate_relevant(p)).collect();
        if relevant.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        // The editor writes, then flushes: that flush covers every write made
        // before it, however late the write's watcher event is delivered (the
        // dev server and the Start rebundler watch independently, and a Start
        // rebuild holds only once it finishes). Holding a pre-flush write again
        // would wait out the cap for a flush that already happened, serving
        // the previous content for minutes. A file whose mtime is unreadable
        // (deleted) stays held, the conservative side.
        if let Some(flushed_at) = inner.last_flush {
            relevant.retain(|p| {
                std::fs::metadata(p)
                    .and_then(|m| m.modified())
                    .ok()
                    .is_none_or(|mtime| mtime > flushed_at)
            });
            if relevant.is_empty() {
                return false;
            }
        }
        if within_flush_grace(inner.empty_flush_at, std::time::Instant::now()) {
            return false;
        }
        let was_empty = inner.pending.is_empty();
        for p in relevant {
            if created.contains(p) && !inner.pending.contains_key(p) {
                inner.born.insert(p.clone());
            }
            inner
                .pending
                .entry(p.clone())
                .or_default()
                .insert("change".to_string());
        }
        if reload {
            self.held_reload
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if was_empty {
            // The cap timer for this hold set: it fires only if nothing
            // flushed after it was armed, the same instant the write-coverage
            // check above compares against.
            let armed = std::time::SystemTime::now();
            inner.armed = Some(armed);
            let state = Arc::clone(state);
            let max_hold = self.max_hold;
            let rt = state.rt.clone();
            rt.spawn(async move {
                tokio::time::sleep(max_hold).await;
                if let Some(gate) = &state.hmr_gate {
                    let expired = {
                        let g = gate.inner.lock().unwrap();
                        // A hold set emptied without a flush may still have
                        // a page reload held with it.
                        let holding = !g.pending.is_empty()
                            || gate.held_reload.load(std::sync::atomic::Ordering::SeqCst);
                        holding && g.armed == Some(armed) && g.last_flush.is_none_or(|f| f < armed)
                    };
                    if expired {
                        gate.flush(&state).await;
                        // What held the gate did not finish: its batch ends here.
                        if let Some(frame) = state.update_progress.hold_let_go() {
                            let _ = state.reload_tx.send(frame);
                        }
                    }
                }
            });
        }
        true
    }

    async fn flush(&self, state: &Arc<ServerState>) -> (Vec<String>, usize) {
        // The reload bit drops inside the same lock that drains the paths, so
        // a concurrent hold either lands entirely before this flush (drained
        // and released here) or entirely after it (held for the next one).
        let (entries, held_reload): (Vec<(PathBuf, std::collections::BTreeSet<String>)>, bool) = {
            let mut inner = self.inner.lock().unwrap();
            inner.last_flush = Some(std::time::SystemTime::now());
            let held_reload = self
                .held_reload
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            inner.empty_flush_at =
                (inner.pending.is_empty() && !held_reload).then(std::time::Instant::now);
            inner.born.clear();
            inner.passed_through.clear();
            (
                std::mem::take(&mut inner.pending).into_iter().collect(),
                held_reload,
            )
        };
        for (p, _) in &entries {
            state.content.settle(p, crate::Baseline::Flushed);
        }
        let files: Vec<String> = entries
            .iter()
            .map(|(p, _)| p.display().to_string())
            .collect();
        let count = entries.len();
        if held_reload || !entries.is_empty() {
            let _ = state.gate_flush_tx.send(());
        }
        if !entries.is_empty() {
            state.dir_cache.lock().unwrap().clear();
            if self.full_reload {
                let _ = state
                    .reload_tx
                    .send(full_reload_frame("hmr-flush", None, None));
            } else {
                let paths: Vec<PathBuf> = entries.into_iter().map(|(p, _)| p).collect();
                let sref: &ServerState = state;
                for message in decide(sref, &paths, &Default::default()).await {
                    let _ = state.reload_tx.send(message);
                }
            }
        }
        (files, count)
    }

    /// `paths` reach the pages without a flush (the gate let them through:
    /// an empty flush's grace window, a write a flush already covered): what
    /// the pages have moves with them. Left behind, a later rewrite of the
    /// older flushed bytes would read as no change and never reach a page
    /// still showing these. Only files a flush released are tracked.
    pub(crate) fn passed(&self, content: &ContentIndex, paths: &[PathBuf]) {
        for p in paths {
            if content.baseline(p, crate::Baseline::Flushed).is_some() {
                content.settle(p, crate::Baseline::Flushed);
            }
        }
    }

    /// `paths` minus the files that came and went without a page seeing
    /// them: the temporary file of an atomic save, written beside its target
    /// and renamed over it. Gone now, such a file is left out when this batch
    /// saw it created (`created`), or when its pending hold began with its
    /// creation in an earlier batch (the save took longer than the quiet
    /// window, so the file was held as created and is only now renamed
    /// away); that hold is dropped. A later event for a path left out this
    /// way (the rename itself, trailing into the next batch) is left out
    /// too. A file the server served as a module is
    /// kept, in either case: a page may have it (a batch lasts as long as
    /// writes keep coming). So is a file that was there at the last flush,
    /// one whose creation the gate let through, and one written back over a
    /// held deletion: the pages know it, and its importers need the reload.
    pub(crate) fn drop_born_and_gone(
        &self,
        content: &ContentIndex,
        paths: Vec<PathBuf>,
        created: &std::collections::HashSet<PathBuf>,
    ) -> Vec<PathBuf> {
        let mut inner = self.inner.lock().unwrap();
        paths
            .into_iter()
            .filter(|p| {
                if std::fs::symlink_metadata(p).is_ok() {
                    inner.passed_through.remove(p);
                    return true;
                }
                let born_held = inner.born.remove(p) && inner.pending.contains_key(p);
                let came_and_went =
                    created.contains(p) || born_held || inner.passed_through.contains(p);
                let unseen = came_and_went && content.never_served(p);
                if unseen {
                    if born_held {
                        inner.pending.remove(p);
                    }
                    inner.passed_through.insert(p.clone());
                }
                !unseen
            })
            .collect()
    }

    /// `paths` minus the files whose content is what the pages have (a
    /// rewrite of the same bytes: an editor regenerating a file before it
    /// flushes, a formatter's no-op pass), as the last flush released it or
    /// a batch the gate let through brought it ([`HmrGate::passed`]). Those
    /// are neither held nor pushed, and a hold still pending for one is
    /// dropped: the file is back to what the pages show. Only a file a flush
    /// released is read; a deleted one always counts as a change.
    pub(crate) fn drop_unchanged(&self, content: &ContentIndex, paths: &[PathBuf]) -> Vec<PathBuf> {
        let unchanged: Vec<&PathBuf> = paths
            .iter()
            .filter(|p| content.unchanged_since(p, crate::Baseline::Flushed))
            .collect();
        if unchanged.is_empty() {
            return paths.to_vec();
        }
        let mut inner = self.inner.lock().unwrap();
        for p in &unchanged {
            inner.pending.remove(*p);
        }
        paths
            .iter()
            .filter(|p| !unchanged.contains(p))
            .cloned()
            .collect()
    }

    fn mode(&self) -> &'static str {
        if self.full_reload {
            "full-reload"
        } else {
            "granular"
        }
    }

    fn status(&self, state: &ServerState) -> serde_json::Value {
        let inner = self.inner.lock().unwrap();
        let mut pending = serde_json::Map::new();
        for (p, events) in &inner.pending {
            pending.insert(
                p.display().to_string(),
                serde_json::json!(events.iter().collect::<Vec<_>>()),
            );
        }
        let held_reload = self.held_reload.load(std::sync::atomic::Ordering::SeqCst);
        serde_json::json!({
            "enabled": true,
            "pending": pending,
            "count": inner.pending.len(),
            "mode": self.mode(),
            "heldReload": held_reload,
            "startedAt": state.started_at_ms,
        })
    }
}

/// The HMR gate for the Start server: hold the reload a rebuild would send until
/// the editor flushes (`POST /__hmr_flush`) or the hold cap releases it.
#[derive(Clone)]
pub struct HmrGateHandle {
    pub(crate) state: Arc<ServerState>,
}

impl HmrGateHandle {
    /// Record the changed paths and hold the reload. False when nothing relevant
    /// changed (build output, caches), in which case the caller reloads now.
    pub fn hold_reload(&self, paths: &[PathBuf]) -> bool {
        let Some(gate) = &self.state.hmr_gate else {
            return false;
        };
        gate.hold(&self.state, paths, &Default::default(), true)
    }

    /// Every write made up to now is covered, as a flush covers the writes
    /// made before it: what the gate holds is let go, with nothing sent (the
    /// caller takes those writes up itself), and a watcher's later report of
    /// such a write is not held.
    pub fn cover_writes_so_far(&self) {
        let Some(gate) = &self.state.hmr_gate else {
            return;
        };
        let mut inner = gate.inner.lock().unwrap();
        inner.last_flush = Some(std::time::SystemTime::now());
        gate.held_reload
            .store(false, std::sync::atomic::Ordering::SeqCst);
        inner.pending.clear();
        inner.born.clear();
    }

    /// Whether the gate still holds anything: changes awaiting a flush, or an
    /// armed page reload. The Start rebuild reads this when it finishes — the
    /// hold itself was taken at the watcher event, so an editor flush that
    /// landed mid-rebuild has already consumed it and the answer is false.
    pub fn reload_is_held(&self) -> bool {
        self.state.hmr_gate.as_ref().is_some_and(|gate| {
            gate.held_reload.load(std::sync::atomic::Ordering::SeqCst)
                || !gate.inner.lock().unwrap().pending.is_empty()
        })
    }

    /// The files whose changes the gate holds.
    pub fn pending_paths(&self) -> Vec<PathBuf> {
        self.state.hmr_gate.as_ref().map_or_else(Vec::new, |gate| {
            gate.inner.lock().unwrap().pending.keys().cloned().collect()
        })
    }

    /// Whether a release reloads the pages rather than applying the held
    /// changes in place (the full-reload knob).
    pub fn full_reload(&self) -> bool {
        self.state
            .hmr_gate
            .as_ref()
            .is_some_and(|gate| gate.full_reload)
    }

    /// Fires once per flush that released something.
    pub fn subscribe_flush(&self) -> broadcast::Receiver<()> {
        self.state.gate_flush_tx.subscribe()
    }
}

pub(crate) async fn hmr_flush(State(state): State<Arc<ServerState>>) -> Response {
    let Some(gate) = &state.hmr_gate else {
        return js_response_json(
            serde_json::json!({ "flushed": [], "count": 0, "mode": "disabled" }),
        );
    };
    let held_reload = gate.held_reload.load(std::sync::atomic::Ordering::SeqCst);
    let (files, count) = gate.flush(&state).await;
    // The pages reload on this flush: a snippet sent on its heels waits for them.
    if flush_reloads_pages(held_reload, count, gate.full_reload) {
        if let Some(bridge) = &state.viewer_bridge {
            bridge.reload_all();
        }
    }
    js_response_json(
        serde_json::json!({ "flushed": files, "count": count, "mode": gate.mode(), "reload": held_reload || count > 0 }),
    )
}

/// Whether a flush reloads the pages for sure: it released something under
/// the full-reload gate. The granular gate applies changes in place, and a
/// reload it still holds (Start holds every batch as one until the run
/// decides, and the run may end in a patch) reaches the pages as a frame the
/// socket marks on its own; a snippet in between runs in the page as it is.
pub(crate) fn flush_reloads_pages(held_reload: bool, count: usize, full_reload: bool) -> bool {
    full_reload && (held_reload || count > 0)
}

pub(crate) async fn hmr_gate_status(
    headers: HeaderMap,
    State(state): State<Arc<ServerState>>,
) -> Response {
    let mut status = match &state.hmr_gate {
        Some(gate) => gate.status(&state),
        None => serde_json::json!({ "enabled": false }),
    };
    // `--viewer-bridge`: how many pages run the dev client, for a tool that
    // asks before it runs anything in them; withheld from a cross-origin page
    // and from a proxy, as the other local endpoints are.
    if let Some(bridge) = &state.viewer_bridge {
        if crate::runtime_env::local_caller(&headers) {
            status["viewerCount"] = bridge.viewer_count().into();
            // Connections so far: a page that reloads leaves the count where it
            // was and moves this, so a tool tells a page back from one that stayed.
            status["connectionSeq"] = bridge.connection_seq().into();
        }
    }
    js_response_json(status)
}

/// A broadcast frame that reloads every page it reaches: a full-reload for
/// all, or for the SPA shell. One for another document reloads only the tabs
/// showing it (the client's rule), which the server cannot tell apart.
pub(crate) fn is_full_reload_frame(text: &str) -> bool {
    text.contains("\"full-reload\"")
        && serde_json::from_str::<serde_json::Value>(text).is_ok_and(|v| {
            v["type"] == "full-reload"
                && v["path"]
                    .as_str()
                    .is_none_or(|p| !p.ends_with(".html") || p == "/index.html")
        })
}

/// Watcher-event paths that count as content changes, per chokidar: data changed or
/// mtime moved. Filters Linux relatime atime noise, where a rebuild's reads of every source looked like edits and re-triggered the rebuild.
pub struct ContentChanges {
    mtimes: std::collections::HashMap<PathBuf, std::time::SystemTime>,
}

impl Default for ContentChanges {
    fn default() -> Self {
        Self::new()
    }
}

impl ContentChanges {
    pub fn new() -> Self {
        Self {
            mtimes: std::collections::HashMap::new(),
        }
    }

    pub fn changed_paths(&mut self, ev: &notify::Event) -> Vec<PathBuf> {
        match &ev.kind {
            notify::EventKind::Access(_) => Vec::new(),
            notify::EventKind::Modify(notify::event::ModifyKind::Metadata(_)) => ev
                .paths
                .iter()
                .filter(|p| self.mtime_moved(p))
                .cloned()
                .collect(),
            _ => {
                for p in &ev.paths {
                    if let Ok(mtime) = std::fs::metadata(p).and_then(|m| m.modified()) {
                        self.mtimes.insert(p.clone(), mtime);
                    }
                }
                ev.paths.clone()
            }
        }
    }

    fn mtime_moved(&mut self, p: &Path) -> bool {
        let Ok(mtime) = std::fs::metadata(p).and_then(|m| m.modified()) else {
            self.mtimes.remove(p);
            return true;
        };
        match self.mtimes.insert(p.to_path_buf(), mtime) {
            Some(prev) => prev != mtime,
            // No baseline (no initial scan): a fresh mtime is a touch that must
            // count once, an old one is the relatime noise this filter ignores.
            None => mtime
                .elapsed()
                .map(|age| age < std::time::Duration::from_secs(10))
                .unwrap_or(true),
        }
    }
}

pub(crate) fn parse_hmr_filter(raw: &str) -> Option<Vec<PathBuf>> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if v.get("action")?.as_str()? != "filter" {
        return None;
    }
    let arr = v.get("modules")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|m| m.as_str().map(PathBuf::from))
            .collect(),
    )
}

/// What `decide` does next with a changed path.
enum Flow {
    /// Keep deciding this path.
    Next,
    /// This path is handled; go to the next one.
    Done,
    /// Stop: send what was collected plus this full-reload frame.
    Reload(String),
}

/// `created`: watcher-reported new paths among `paths` (the rest are edits, or
/// removals). Async, not block_on: also reached from async handlers, and block_on inside panicked (runtime within a runtime).
pub(crate) async fn decide(
    state: &ServerState,
    paths: &[PathBuf],
    created: &std::collections::HashSet<PathBuf>,
) -> Vec<String> {
    if !state.hmr_enabled {
        return Vec::new();
    }
    let mut messages: Vec<String> = Vec::new();
    let mut updates: Vec<serde_json::Value> = Vec::new();

    let source_changed = paths.iter().any(|p| {
        gate_relevant(p)
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| COMPILABLE.contains(&e))
    });
    if source_changed {
        let timestamp = hmr_now();
        for url in state.tailwind_urls.lock().unwrap().iter() {
            updates.push(update_entry("css-update", url, timestamp));
        }
    }

    // The batch's own list, copied only once a path joins or leaves it.
    let mut paths: Cow<'_, [PathBuf]> = Cow::Borrowed(paths);
    retry_failed_resolves(state, &mut paths);
    for importer in glob_importers_hit(state, &paths) {
        crate::log_info!("hmr", "glob importer {importer} re-expanded");
        state.mtime_keys.lock().unwrap().remove(&importer);
        state.memory.lock().unwrap().remove(&importer);
        let file = state.root.join(importer.trim_start_matches('/'));
        if !paths.contains(&file) {
            paths.to_mut().push(file);
        }
    }

    // Vite's default watch ignores: `**/node_modules/**` and `**/.git/**`
    // at any depth (a nested package's node_modules included).
    let watched =
        |path: &PathBuf| gate_relevant(path) && !path.components().any(|c| c.as_os_str() == ".git");
    if !paths.iter().all(watched) {
        paths.to_mut().retain(watched);
    }
    // Each file's hotUpdate runs concurrently, as Vite's watcher handles each
    // event on its own: a hook that debounces a burst by awaiting a timer and
    // checking for a newer call sees that newer call. The outcomes are then
    // applied in path order.
    //
    // One stamp per changed file, as Vite's handleHMRUpdate takes one
    // `monotonicDateNow()` per event: the hooks' `timestamp`, the graph's
    // stamps and the update payload all carry it.
    let stamps: Vec<u64> = paths.iter().map(|_| hmr_now()).collect();
    let hooked = futures_util::future::join_all(paths.iter().zip(&stamps).map(
        |(path, &timestamp)| async move {
            let (mut messages, mut updates) = (Vec::new(), Vec::new());
            let flow = match &state.plugins {
                Some(host) => {
                    run_plugin_hooks(
                        state,
                        host,
                        path,
                        created,
                        timestamp,
                        &mut messages,
                        &mut updates,
                    )
                    .await
                }
                None => Flow::Next,
            };
            (flow, messages, updates)
        },
    ))
    .await;
    for ((path, &timestamp), (mut flow, hook_messages, hook_updates)) in
        paths.iter().zip(&stamps).zip(hooked)
    {
        messages.extend(hook_messages);
        updates.extend(hook_updates);
        if let Flow::Next = flow {
            flow = decide_file(state, path, timestamp, &mut updates);
        }
        if let Flow::Reload(frame) = flow {
            messages.push(frame);
            return messages;
        }
    }

    if !updates.is_empty() {
        messages.push(update_frame(updates));
    }
    messages
}

/// The graph node of a file a plugin watched from a module's load or
/// transform (`this.addWatchFile`): Vite's file-only entry
/// (`moduleGraph.createFileOnlyEntry`), a node of its own beside the module
/// the same file may also be, imported by the module that watched it.
pub(crate) fn watch_node(state: &ServerState, file: &Path) -> PathBuf {
    let file = canonicalize_memo(state, &file.to_string_lossy());
    PathBuf::from(format!("{WATCH_NODE}{}", file.display()))
}

const WATCH_NODE: &str = "/@oj-watch";

/// Whether a graph node is a sheet's watch file ([`watch_node`]).
pub(crate) fn is_watch_node(node: &Path) -> bool {
    node.starts_with(WATCH_NODE)
}

/// The graph node of a file a module other than a sheet watched: the node of
/// the file's url, as Vite's importAnalysis adds `normalizeUrl(file)` to the
/// module's imported urls. The file's own module when it is one, so a
/// self-accepting watched module takes its edit itself.
pub(crate) fn watch_url_node(state: &ServerState, file: &Path) -> PathBuf {
    if file.starts_with(&state.root) {
        return PathBuf::from(url_of(&state.root, file));
    }
    let real = canonicalize_memo(state, &file.to_string_lossy());
    PathBuf::from(url_of(&state.root, &real))
}

/// Vite resolves through rolldown's native `vite_resolve` plugin, whose
/// `watchChange` clears its resolver cache on a create or delete and keeps it
/// on an update. oj's resolvers cache lookups too, misses included, and drop
/// them on the same events, from the watcher itself, ahead of HMR
/// (`server.hmr: false`, a held editor gate and a full-reload flush never
/// reach [`decide`]). Without it an alias import of a created file
/// (`@/lib/x`) stays a bare package to the SSR runtime until the importer is
/// edited again. The events are the ones plugins' `watchChange` gets.
pub(crate) fn drop_resolver_misses(
    state: &ServerState,
    paths: &[PathBuf],
    created: &std::collections::HashSet<PathBuf>,
) {
    // A tsconfig or jsconfig edit changes the `paths` Vite's own resolver
    // reads (vite-tsconfig-paths hears it through the host's watcher).
    // Any JSON file: a tsconfig reached through `extends` or a custom
    // `configNames` entry has any name.
    let tsconfig = |p: &PathBuf| p.extension().is_some_and(|e| e == "json");
    if paths
        .iter()
        .any(|p| tsconfig(p) || change_type(state, p, created) != "update")
    {
        // Each resolver drops its own lookups; the tsconfig projects they
        // share go only for a change that can reach them (a tsconfig, a
        // file one leads to), and then the line about the configs the
        // stand-in drops is due again (the plugin re-parses and logs on its
        // watcher's tsconfig events alone).
        let changed = || paths.iter().map(PathBuf::as_path);
        let dropped = state.resolver.clear_cache_for(changed())
            | state.require_resolver.clear_cache_for(changed())
            | state.ssr_resolver.clear_cache_for(changed())
            | state.ssr_external_resolver.clear_cache_for(changed());
        if let Some(host) = &state.plugins {
            host.clear_environment_resolvers();
        }
        if dropped {
            crate::report_tsconfig_errors(&state.resolver);
        }
    }
}

/// A created file may be one a module failed to import: re-process those importers
/// (Vite's `_hasResolveFailedErrorModules`); notify can't tell create from modify, so exists-but-not-in-graph counts as new.
fn retry_failed_resolves(state: &ServerState, paths: &mut Cow<'_, [PathBuf]>) {
    let new_file = paths.iter().any(|p| {
        p.is_file()
            && !state
                .graph
                .lock()
                .unwrap()
                .contains(Path::new(&url_of(&state.root, p)))
    });
    if !new_file {
        return;
    }
    let failed: Vec<String> = state.resolve_failed.lock().unwrap().drain().collect();
    if failed.is_empty() {
        return;
    }
    let paths = paths.to_mut();
    for url in failed {
        paths.push(state.root.join(url.trim_start_matches('/')));
    }
}

/// A file created/deleted under an `import.meta.glob` pattern re-expands the
/// importer: update it as if edited (Vite's importMetaGlob hotUpdate).
fn glob_importers_hit(state: &ServerState, paths: &[PathBuf]) -> Vec<String> {
    let globs = state.glob_importers.lock().unwrap();
    if globs.is_empty() {
        return Vec::new();
    }
    let graph = state.graph.lock().unwrap();
    let mut hit: Vec<String> = Vec::new();
    for p in paths {
        let known = graph.contains(Path::new(&url_of(&state.root, p)));
        if p.exists() && known {
            continue;
        }
        let file = p.to_string_lossy().replace('\\', "/");
        for (importer, patterns) in globs.iter() {
            if patterns.iter().any(|m| m.is_match(&file)) && !hit.contains(importer) {
                hit.push(importer.clone());
            }
        }
    }
    hit
}

/// Vite hands plugins the change kind: "create" (chokidar add), "update", and a
/// removed file still reaches the hooks as "delete".
fn change_type(
    state: &ServerState,
    path: &PathBuf,
    created: &std::collections::HashSet<PathBuf>,
) -> &'static str {
    if !path.exists() {
        "delete"
    } else if created.contains(path)
        && !state
            .graph
            .lock()
            .unwrap()
            .contains(Path::new(&url_of(&state.root, path)))
    {
        // Newly created and never served: a file the graph already holds
        // was only rewritten (editors that replace files on save).
        "create"
    } else {
        "update"
    }
}

/// The environments' containers a hook goes to, client first (Vite's
/// order): each container whose own plugins have it. A Start client bundle's
/// container is the client environment's, whose hooks the dev host's own
/// container already runs (its plugins are a subset of the same instances).
fn hook_hosts(
    state: &ServerState,
    wants: fn(&PluginHost) -> bool,
) -> Vec<(&'static str, &Arc<PluginHost>)> {
    let ssr = state.plugins_ssr.as_ref().map(|h| ("ssr", h));
    state
        .plugins
        .as_ref()
        .map(|h| ("client", h))
        .into_iter()
        .chain(ssr)
        .filter(|(_, h)| wants(h))
        .collect()
}

/// The `modules` argument of the ssr environment's `hotUpdate`: its own
/// graph's module for the file (Vite hands each environment its own).
fn ssr_hot_update_modules_json(state: &ServerState, path: &Path) -> String {
    if !state.ssr_modules.lock().unwrap().contains(path) {
        return "[]".to_string();
    }
    let file = path.display().to_string();
    serde_json::json!([{
        "url": url_of(&state.root, path),
        "id": file,
        "file": file,
        "isSelfAccepting": false,
        "importers": [],
    }])
    .to_string()
}

/// The `modules` argument of `hotUpdate` for a path, as JSON.
fn hot_update_modules_json(state: &ServerState, path: &Path) -> String {
    let hmr_url = url_of(&state.root, path);
    let g = state.graph.lock().unwrap();
    match g.node(Path::new(&hmr_url)) {
        Some(n) => serde_json::json!([{
            "url": hmr_url,
            "id": hmr_url,
            "isSelfAccepting": n.is_self_accepting,
            "importers": n
                .importers
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
        }])
        .to_string(),
        None => "[]".to_string(),
    }
}

/// Vite's chokidar telling the dev server watcher's listeners of a settled
/// batch (`add`, `change`, `unlink`, each then `all`), ahead of the reload,
/// `watchChange` and HMR, as its listeners hear an event in the tick it
/// lands. Its default `ignored` leaves `.git` and `node_modules` out.
pub(crate) async fn run_watcher_events(
    state: &ServerState,
    paths: &[PathBuf],
    created: &std::collections::HashSet<PathBuf>,
) {
    let Some(host) = &state.plugins else {
        return;
    };
    let changes: Vec<(String, &str)> = paths
        .iter()
        .filter(|path| gate_relevant(path) && !path.components().any(|c| c.as_os_str() == ".git"))
        .map(|path| {
            (
                path.display().to_string(),
                watcher_event_type(path, created),
            )
        })
        .collect();
    if changes.is_empty() {
        return;
    }
    if let Err(e) = host.watcher_events(&changes).await {
        crate::log_error!("hmr", "the plugin host's watcher listeners failed: {e}");
    }
}

/// chokidar's event for a settled change: `unlink` when gone, `add` when it
/// appeared in the batch, else `change` (as `create` / `delete` / `update`).
fn watcher_event_type(path: &Path, created: &std::collections::HashSet<PathBuf>) -> &'static str {
    if !path.exists() {
        "delete"
    } else if created.contains(path) {
        "create"
    } else {
        "update"
    }
}

/// Vite's `pluginContainer.watchChange` for each environment, on every
/// watched change: its watcher awaits it before invalidating the module graph
/// and before HMR, which `server.hmr: false` skips and the editor gate holds,
/// so it runs here once per change and never from `decide`.
pub(crate) async fn run_watch_change(
    state: &ServerState,
    paths: &[PathBuf],
    created: &std::collections::HashSet<PathBuf>,
) {
    let hosts = hook_hosts(state, PluginHost::wants_watch_change);
    if hosts.is_empty() {
        return;
    }
    let hosts = &hosts;
    // Concurrent across files, as Vite's watcher handles each event on its own.
    let changes = paths
        .iter()
        .filter(|path| gate_relevant(path) && !path.components().any(|c| c.as_os_str() == ".git"))
        .map(|path| async move {
            let file = path.display().to_string();
            let change_type = change_type(state, path, created);
            for (env, host) in hosts {
                if let Err(e) = host.watch_change(&file, change_type).await {
                    let hook = if *env == "client" {
                        "watchChange".to_string()
                    } else {
                        format!("watchChange ({env})")
                    };
                    crate::log_error!("hmr", "{hook} failed for {file}: {e}");
                    emit_hook_failure(&hook, &file, &e);
                }
            }
        });
    futures_util::future::join_all(changes).await;
}

/// Dispatch `hotUpdate` for a path to the client and ssr environments.
async fn run_plugin_hooks(
    state: &ServerState,
    host: &PluginHost,
    path: &PathBuf,
    created: &std::collections::HashSet<PathBuf>,
    ts: u64,
    messages: &mut Vec<String>,
    updates: &mut Vec<serde_json::Value>,
) -> Flow {
    let ssr_host = state.plugins_ssr.as_ref().filter(|h| h.wants_hot_update());
    if !host.wants_hot_update() && ssr_host.is_none() {
        return Flow::Next;
    }
    let file = path.display().to_string();
    let change_type = change_type(state, path, created);
    let modules_json = hot_update_modules_json(state, path);
    // The client's hooks first, then the ssr environment's, as Vite's
    // handleHMRUpdate runs the client environment before the others.
    let client = if host.wants_hot_update() {
        host.handle_hot_update(&file, ts, change_type, &modules_json)
            .await
    } else {
        Ok(None)
    };
    if let Some(ssr) = ssr_host {
        // Its result steers no client update (the ssr environment has
        // no browser); only a throwing hook is worth reporting.
        if let Err(e) = ssr
            .handle_hot_update(
                &file,
                ts,
                change_type,
                &ssr_hot_update_modules_json(state, path),
            )
            .await
        {
            crate::log_error!("hmr", "hotUpdate (ssr) failed for {file}: {e}");
            emit_hook_failure("hotUpdate (ssr)", &file, &e);
        }
    }
    match client {
        // Vite (hmr.ts): a throwing hotUpdate is logged, sent as an
        // error payload, and no update is dispatched for that file.
        Err(e) => {
            crate::log_error!("hmr", "hotUpdate failed for {file}: {e}");
            emit_hook_failure("hotUpdate", &file, &e);
            messages.push(error_frame(&e));
            Flow::Done
        }
        // Vite's `hmr()` with no modules left: nothing to update, except
        // that an html page still reloads ("html file cannot be hot
        // updated"), which the default decision does.
        Ok(Some(d)) if d == "skip" && path.extension().is_some_and(|e| e == "html") => Flow::Next,
        Ok(Some(d)) if d == "skip" => {
            crate::log_info!("hmr", "change {file} -> HMR suppressed by plugin");
            Flow::Done
        }
        Ok(Some(d)) if d == "full-reload" => {
            crate::log_info!("hmr", "change {file} -> full-reload (plugin)");
            Flow::Reload(full_reload_frame("plugin", None, Some(path)))
        }
        Ok(Some(d)) => match parse_hmr_filter(&d) {
            Some(seeds) => plugin_filtered_update(state, &file, path, &seeds, ts, updates),
            None => Flow::Next,
        },
        Ok(None) => Flow::Next,
    }
}

/// A throwing watcher-driven plugin hook, as a diagnostics record.
fn emit_hook_failure(hook: &str, file: &str, error: &str) {
    oj_diag::emit(
        oj_diag::Event::new(oj_diag::Kind::PluginHook, format!("{hook} failed: {error}"))
            .source(oj_diag::Source::Plugin)
            .module(file.to_string()),
    );
}

/// Stamp the chain an update of each of `seeds` invalidates (see
/// `ModuleGraph::dirty_closure`) with `timestamp`, so re-fetched importers
/// point at new versions of unchanged deps, and drop the chain's mtime
/// fast-path keys so each module recompiles with the stamps: Vite's
/// `updateModules` calling `moduleGraph.invalidateModule(mod, seen,
/// timestamp, true)` for every module of the update.
fn stamp_chains(state: &ServerState, seeds: &[&Path], timestamp: u64) {
    let dirty: Vec<PathBuf> = {
        let mut g = state.graph.lock().unwrap();
        let mut dirty = Vec::new();
        for seed in seeds {
            dirty.extend(g.stamp_update(seed, timestamp));
        }
        dirty
    };
    let mut keys = state.mtime_keys.lock().unwrap();
    for d in &dirty {
        for_url_variants(&d.to_string_lossy(), |url| {
            keys.remove(url);
        });
    }
}

/// Vite's hard invalidation of one module (`moduleGraph.invalidateModule`
/// without `softInvalidate`, as `onFileChange` and `updateModules` call it):
/// its next request transforms it again, and each importer whose output
/// inlines it (a stylesheet) with it. A hard-invalidated module drops its
/// mtime fast-path key, so its next request recomputes the cache key, which
/// carries the new invalidation stamp.
pub(crate) fn hard_invalidate(state: &ServerState, url: &str) {
    let hard = state
        .graph
        .lock()
        .unwrap()
        .invalidate_on_change(Path::new(url), |m| !is_style_url(&m.to_string_lossy()));
    let mut keys = state.mtime_keys.lock().unwrap();
    for module in hard {
        for_url_variants(&module.to_string_lossy(), |url| {
            keys.remove(url);
        });
    }
}

/// A `hotUpdate` that returned a module subset: those modules are the
/// update's, as Vite's `updateModules(environment, file, hotContext.modules,
/// timestamp)` takes them. Each is invalidated whatever the outcome (its
/// transform runs again: a returned module is often not the changed file but
/// one generated from it), then propagated from to its boundaries, each entry
/// naming the module its boundary accepts (`acceptedVia`).
fn plugin_filtered_update(
    state: &ServerState,
    file: &str,
    path: &Path,
    seeds: &[PathBuf],
    timestamp: u64,
    updates: &mut Vec<serde_json::Value>,
) -> Flow {
    for seed in seeds {
        hard_invalidate(state, &seed.display().to_string());
    }
    let seed_refs: Vec<&Path> = seeds.iter().map(PathBuf::as_path).collect();
    let targets = {
        let graph = state.graph.lock().unwrap();
        seeds.iter().try_fold(Vec::new(), |mut all, seed| {
            all.extend(graph.update_targets(seed)?);
            Ok::<_, String>(all)
        })
    };
    match targets {
        Ok(mut targets) => {
            targets.sort();
            targets.dedup();
            let boundaries: Vec<&Path> = targets.iter().map(|t| t.boundary.as_path()).collect();
            crate::log_info!(
                "hmr",
                "change {file} -> plugin-filtered update {boundaries:?}"
            );
            stamp_chains(state, &seed_refs, timestamp);
            // A `<link>`-loaded sheet swaps its link, as on the default
            // path (Vite types each entry by its boundary, `css-update` for
            // a sheet the page links).
            updates.extend(targets.iter().map(|t| {
                let sheet = t.boundary.display().to_string();
                if is_style_url(&sheet) && link_loaded(state, &sheet) {
                    update_entry("css-update", &sheet, timestamp)
                } else {
                    update_entry_for(t, timestamp, None)
                }
            }));
            Flow::Done
        }
        Err(reason) => {
            crate::log_info!("hmr", "change {file} -> full-reload ({reason})");
            Flow::Reload(full_reload_frame(&reason, None, Some(path)))
        }
    }
}

/// The non-plugin decision for a path: the modules that watched it, `<link>`
/// stylesheets, html pages, then a graph walk to the accepting boundaries.
fn decide_file(
    state: &ServerState,
    path: &Path,
    timestamp: u64,
    updates: &mut Vec<serde_json::Value>,
) -> Flow {
    if let Flow::Reload(frame) = watchers_update(state, path, timestamp, updates) {
        return Flow::Reload(frame);
    }

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if is_style_ext(ext) {
        let url = url_of(&state.root, path);
        // A stylesheet nothing imports is loaded by a `<link>`: swap the link
        // rather than dispatching a JS update it has no handler for.
        // Nor imports its `?inline` module (a node of its own).
        // One a page was served: a sheet the graph has never seen is on no
        // page, and Vite finds no module for it.
        let served = {
            let g = state.graph.lock().unwrap();
            g.contains(Path::new(&url)) || g.contains(Path::new(&format!("{url}?inline")))
        };
        if served && link_loaded(state, &url) {
            crate::log_info!("hmr", "change {url} -> css-update");
            updates.push(update_entry("css-update", &url, timestamp));
            return Flow::Done;
        }
    }
    if ext == "html" {
        // Vite names the edited page so only the tab showing it reloads; the
        // reason keeps the absolute path oj's own tooling reads.
        let page = url_of(&state.root, path);
        crate::log_info!("hmr", "change {} -> full-reload", path.display());
        return Flow::Reload(full_reload_frame(
            &path.display().to_string(),
            Some(&page),
            Some(path),
        ));
    }
    let url = url_of(&state.root, path);
    // Any other file updates only as something's dep: a PostCSS plugin's
    // `dependency` sits in Vite's graph whatever its extension, and so does
    // a file a module's plugins watched.
    let css_dep = || {
        state
            .graph
            .lock()
            .unwrap()
            .node(Path::new(&url))
            .is_some_and(|n| {
                n.importers.iter().any(|p| {
                    is_style_url(&p.to_string_lossy())
                        || state
                            .watch_edges
                            .lock()
                            .unwrap()
                            .contains(p, Path::new(&url))
                })
            })
    };
    // An imported asset is a URL module: its importers re-import it under a new
    // `?t=` and get a url its `<img>` refetches, as in Vite. A file a plugin
    // makes a module of (`.mdx`) is in the graph like any module and updates
    // like one: Vite's `handleHMRUpdate` walks the graph for every changed
    // file, whatever its extension.
    if !(COMPILABLE.contains(&ext)
        || is_style_ext(ext)
        || ext == "json"
        || is_asset_ext(ext)
        || oj_compiler::assets::is_included_asset(&state.root, &path.to_string_lossy())
        || plugin_claims_url(state, &url)
        || css_dep())
    {
        return Flow::Done;
    }
    let inline = is_style_ext(ext).then(|| format!("{url}?inline"));
    {
        let g = state.graph.lock().unwrap();
        let inline_known = inline.as_ref().is_some_and(|i| g.contains(Path::new(i)));
        if !g.contains(Path::new(&url)) && !inline_known {
            return Flow::Done;
        }
    }
    match graph_update_targets(state, &url, is_style_ext(ext)) {
        Ok(targets) => {
            let boundaries: Vec<&Path> = targets.iter().map(|t| t.boundary.as_path()).collect();
            crate::log_info!("hmr", "change {url} -> update {boundaries:?}");
            let mut seeds = vec![Path::new(&url)];
            seeds.extend(inline.as_deref().map(Path::new));
            stamp_chains(state, &seeds, timestamp);
            if targets.is_empty() {
                crate::log_info!(
                    "hmr",
                    "change {url} -> no update (nothing loaded imports it)"
                );
            }
            // A dep of a `<link>`-loaded sheet (its `url()` asset, an
            // `@import`) swaps the link, as Vite's css-analysis updates it.
            for t in &targets {
                let sheet = t.boundary.display().to_string();
                let entry = if is_style_url(&sheet) && sheet != url && link_loaded(state, &sheet) {
                    update_entry("css-update", &sheet, timestamp)
                } else {
                    update_entry_for(t, timestamp, None)
                };
                // Once: a sheet that watched the file named the same
                // boundary already (`watchers_update`).
                if !updates.contains(&entry) {
                    updates.push(entry);
                }
            }
            Flow::Done
        }
        Err(reason) => {
            // As Vite invalidates the file's modules before it decides: the
            // page that reloads gets them transformed again.
            let mut seeds = vec![Path::new(&url)];
            seeds.extend(inline.as_deref().map(Path::new));
            stamp_chains(state, &seeds, timestamp);
            crate::log_info!("hmr", "change {url} -> full-reload ({reason})");
            Flow::Reload(full_reload_frame(&reason, None, Some(path)))
        }
    }
}

/// A file plugins watched from a module's load or transform updates that
/// module, as Vite's `handleHMRUpdate` takes the file's modules
/// (`getModulesByFile`: its file-only entry among them) and walks up from
/// each: Tailwind watches every source it scans from the sheet's transform,
/// so an edit to one swaps the sheet. A file watched from anywhere else
/// (`buildStart`, `server.watcher.add`) is in no module's imports and
/// updates nothing by itself; neither reloads the page for being watched.
/// The file may be a module too, which the caller decides next.
fn watchers_update(
    state: &ServerState,
    path: &Path,
    timestamp: u64,
    updates: &mut Vec<serde_json::Value>,
) -> Flow {
    let node = watch_node(state, path);
    let targets = {
        let g = state.graph.lock().unwrap();
        if !g.contains(&node) {
            return Flow::Next;
        }
        g.update_targets(&node)
    };
    // Whatever the outcome, as Vite invalidates a changed file's modules
    // before it decides between an update and a reload: the watchers
    // transform again, for the page that reloads too.
    stamp_chains(state, &[&node], timestamp);
    match targets {
        Ok(targets) => {
            let boundaries: Vec<&Path> = targets.iter().map(|t| t.boundary.as_path()).collect();
            crate::log_info!(
                "hmr",
                "change {} -> update {boundaries:?} (watched by)",
                path.display()
            );
            for t in &targets {
                let boundary = t.boundary.display().to_string();
                let entry = if is_style_url(&boundary) && link_loaded(state, &boundary) {
                    update_entry("css-update", &boundary, timestamp)
                } else {
                    update_entry_for(t, timestamp, None)
                };
                // The watcher may be the file's own boundary as a module.
                if !updates.contains(&entry) {
                    updates.push(entry);
                }
            }
            Flow::Next
        }
        Err(reason) => {
            crate::log_info!("hmr", "change {} -> full-reload ({reason})", path.display());
            Flow::Reload(full_reload_frame(&reason, None, Some(path)))
        }
    }
}

/// Whether a stylesheet is loaded by a `<link>`: nothing imports it, nor its
/// `?inline` module (a node of its own). Vite's `?direct` node for it updates
/// with `css-update`, which swaps the link.
fn link_loaded(state: &ServerState, url: &str) -> bool {
    let inline = format!("{url}?inline");
    let g = state.graph.lock().unwrap();
    [url, inline.as_str()]
        .iter()
        .all(|u| g.node(Path::new(u)).is_none_or(|n| n.importers.is_empty()))
}

/// A changed stylesheet may also be inlined into OTHER sheets (@import, sass @use):
/// each importer must hot-swap too; oj keeps one node per path, so css importers are seeded explicitly.
fn graph_update_targets(
    state: &ServerState,
    url: &str,
    is_style: bool,
) -> Result<Vec<oj_graph::UpdateTarget>, String> {
    if !is_style {
        return state.graph.lock().unwrap().update_targets(Path::new(url));
    }
    // The sheet's own node (an import's `<style>`) and its `?inline` module,
    // which never self-accepts: an edit reaches whatever imports its text.
    let mut targets = Vec::new();
    for node in [url.to_string(), format!("{url}?inline")] {
        let known = state.graph.lock().unwrap().contains(Path::new(&node));
        if known {
            targets.extend(
                state
                    .graph
                    .lock()
                    .unwrap()
                    .update_targets(Path::new(&node))?,
            );
        }
    }
    let css_importers: Vec<PathBuf> = {
        let g = state.graph.lock().unwrap();
        g.node(Path::new(url))
            .map(|n| {
                n.importers
                    .iter()
                    .filter(|p| is_style_url(&p.to_string_lossy()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    for importer in css_importers {
        // A css importer that cannot reach a boundary needs the
        // same full reload the direct walk would force.
        targets.extend(state.graph.lock().unwrap().update_targets(&importer)?);
    }
    targets.sort();
    targets.dedup();
    Ok(targets)
}

#[cfg(test)]
mod ping_tests {
    use std::time::Duration;

    #[test]
    fn the_keepalive_interval_defaults_and_turns_off_with_zero() {
        assert_eq!(super::hmr_ping(None), Some(super::DEFAULT_HMR_PING));
        assert_eq!(super::hmr_ping(Some(0)), None);
        assert_eq!(super::hmr_ping(Some(250)), Some(Duration::from_millis(250)));
        assert_eq!(
            super::hmr_ping(Some(u64::MAX)),
            Some(Duration::from_millis(super::MAX_HMR_PING_MS)),
            "clamped to a day"
        );
        assert_eq!(super::ping_millis(None), 0);
        assert_eq!(super::ping_millis(Some(Duration::from_millis(250))), 250);
        // Under a millisecond still pings, rather than reading as none.
        assert_eq!(super::ping_millis(Some(Duration::from_micros(10))), 1);
    }

    #[test]
    fn either_end_waits_two_pings_and_a_grace_capped_at_ten_seconds() {
        assert_eq!(
            super::silent_deadline(Duration::from_millis(300)),
            Duration::from_millis(900)
        );
        assert_eq!(
            super::silent_deadline(Duration::from_secs(15)),
            Duration::from_secs(40)
        );
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::Baseline::Flushed;
    /// A flush marks the pages only when it reloads them for sure: under the
    /// full-reload gate, for anything it released. A held reload under the
    /// granular gate may still end in a patch (Start decides per run), so the
    /// socket marks it when the reload frame goes out, not the flush.
    #[test]
    fn a_flush_marks_the_pages_only_under_the_full_reload_gate() {
        assert!(flush_reloads_pages(true, 0, true));
        assert!(flush_reloads_pages(false, 2, true));
        assert!(
            !flush_reloads_pages(true, 0, false),
            "a held reload Start may patch"
        );
        assert!(
            !flush_reloads_pages(false, 2, false),
            "changes applied in place"
        );
        assert!(!flush_reloads_pages(false, 0, true), "nothing released");
    }

    fn gate() -> HmrGate {
        HmrGate {
            full_reload: true,
            max_hold: Duration::from_secs(240),
            inner: Mutex::new(GateInner::default()),
            held_reload: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oj-gate-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The rename that takes a temporary file away can be reported a batch
    /// after the one that saw the file created and already gone: there it
    /// is no creation, only a path that is gone, and it is left out again.
    /// A path that was never reported as created is a deletion, and kept.
    #[test]
    fn an_event_trailing_a_file_that_came_and_went_is_left_out() {
        let d = dir("trailing");
        let (tmp, known) = (d.join("color.js.tmp"), d.join("known.js"));
        let (gate, content) = (gate(), ContentIndex::default());
        let created: std::collections::HashSet<PathBuf> = [tmp.clone()].into();
        let none = std::collections::HashSet::new();

        assert!(gate
            .drop_born_and_gone(&content, vec![tmp.clone()], &created)
            .is_empty());
        assert_eq!(
            gate.drop_born_and_gone(&content, vec![tmp.clone(), known.clone()], &none),
            vec![known]
        );

        // Written again and still there, it is a file like any other, and
        // its going afterwards is a deletion.
        std::fs::write(&tmp, "x").unwrap();
        assert_eq!(
            gate.drop_born_and_gone(&content, vec![tmp.clone()], &none),
            vec![tmp.clone()]
        );
        std::fs::remove_file(&tmp).unwrap();
        assert_eq!(
            gate.drop_born_and_gone(&content, vec![tmp.clone()], &none),
            vec![tmp]
        );
    }

    #[test]
    fn a_rewrite_of_the_flushed_content_reaches_no_page() {
        let d = dir("noop");
        let tree = d.join("routeTree.gen.ts");
        std::fs::write(&tree, "export const routes = 1;\n").unwrap();
        let (gate, content) = (gate(), ContentIndex::default());
        content.settle(&tree, Flushed);

        // The same bytes again: dropped.
        std::fs::write(&tree, "export const routes = 1;\n").unwrap();
        assert!(gate
            .drop_unchanged(&content, std::slice::from_ref(&tree))
            .is_empty());

        // New bytes: a change, held as always.
        std::fs::write(&tree, "export const routes = 2;\n").unwrap();
        assert_eq!(
            gate.drop_unchanged(&content, std::slice::from_ref(&tree)),
            vec![tree.clone()]
        );

        // A file no flush released passes.
        let other = d.join("never-flushed.ts");
        assert_eq!(
            gate.drop_unchanged(&content, std::slice::from_ref(&other)),
            vec![other]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_back_to_its_flushed_content_drops_its_pending_hold() {
        let d = dir("revert");
        let app = d.join("App.tsx");
        std::fs::write(&app, "a").unwrap();
        let (gate, content) = (gate(), ContentIndex::default());
        content.settle(&app, Flushed);
        // An edit is held, then reverted before the flush.
        gate.inner
            .lock()
            .unwrap()
            .pending
            .entry(app.clone())
            .or_default()
            .insert("change".to_string());
        std::fs::write(&app, "a").unwrap();
        assert!(gate
            .drop_unchanged(&content, std::slice::from_ref(&app))
            .is_empty());
        assert!(
            gate.inner.lock().unwrap().pending.is_empty(),
            "the pages already show this content: nothing is left to release"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_write_the_gate_let_through_moves_what_the_pages_have() {
        let d = dir("passed");
        let app = d.join("App.tsx");
        std::fs::write(&app, "A").unwrap();
        let (gate, content) = (gate(), ContentIndex::default());
        content.settle(&app, Flushed);
        // B reaches the pages without a flush (an empty flush's grace window).
        std::fs::write(&app, "B").unwrap();
        assert_eq!(
            gate.drop_unchanged(&content, std::slice::from_ref(&app)),
            vec![app.clone()]
        );
        gate.passed(&content, std::slice::from_ref(&app));
        // Back to A: the pages show B, so this is a change, not a no-op.
        std::fs::write(&app, "A").unwrap();
        assert_eq!(
            gate.drop_unchanged(&content, std::slice::from_ref(&app)),
            vec![app.clone()],
            "a revert to the older flushed bytes was dropped while the pages show B"
        );
        // A file no flush released stays untracked.
        let other = d.join("other.ts");
        std::fs::write(&other, "x").unwrap();
        gate.passed(&content, std::slice::from_ref(&other));
        assert_eq!(content.baseline(&other, Flushed), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_page_that_fetched_the_held_edit_keeps_its_revert_held() {
        let d = dir("served-race");
        let color = d.join("color.js");
        std::fs::write(&color, "X").unwrap();
        let (gate, content) = (gate(), ContentIndex::default());
        content.settle(&color, Flushed);
        // W lands and is held; a page fetches it anyway (a reload, another
        // tab, a fetch racing the flush).
        std::fs::write(&color, "W").unwrap();
        gate.inner
            .lock()
            .unwrap()
            .pending
            .entry(color.clone())
            .or_default()
            .insert("change".to_string());
        content.served(&color, crate::bytes_hash(b"W"));
        // Back to X: the page showing W still needs it, so the hold stays.
        std::fs::write(&color, "X").unwrap();
        assert_eq!(
            gate.drop_unchanged(&content, std::slice::from_ref(&color)),
            vec![color.clone()]
        );
        assert!(
            gate.inner.lock().unwrap().pending.contains_key(&color),
            "the revert's hold was dropped while a page shows W"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_deleted_file_is_always_a_change() {
        let d = dir("delete");
        let gone = d.join("gone.ts");
        std::fs::write(&gone, "x").unwrap();
        let (gate, content) = (gate(), ContentIndex::default());
        content.settle(&gone, Flushed);
        std::fs::remove_file(&gone).unwrap();
        assert_eq!(
            gate.drop_unchanged(&content, std::slice::from_ref(&gone)),
            vec![gone.clone()]
        );
        // Flushed while missing: recreated with the old bytes, it is new again.
        content.settle(&gone, Flushed);
        std::fs::write(&gone, "x").unwrap();
        assert_eq!(
            gate.drop_unchanged(&content, std::slice::from_ref(&gone)),
            vec![gone]
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// The dev client's custom events for a socket the inner server does not
/// own (Start's page socket): what [`handle_client_message`] makes of them
/// server-side, the broadcast to other pages left to that socket's owner.
#[derive(Clone)]
pub struct ClientEvents {
    pub(crate) state: Arc<ServerState>,
}

impl ClientEvents {
    /// A page's dev client connected: counted as a viewer while the guard
    /// lives, when the bridge is on.
    pub fn viewer(&self) -> Option<Viewer> {
        self.state.viewer_bridge.as_ref().map(ViewerBridge::connect)
    }

    /// A `{type:"custom", event, data}` frame from the page.
    pub fn custom(&self, event: &str, data: &serde_json::Value, viewer: Option<&Viewer>) {
        match event {
            viewer_bridge::EXECUTE_RESULT_EVENT => {
                if let (Some(bridge), Some(viewer)) = (&self.state.viewer_bridge, viewer) {
                    bridge.record(viewer, data);
                }
            }
            "vite:forward-console" => ingest_forward_console(&self.state, data, viewer),
            "oj:hmr-result" => ingest_hmr_result(data),
            _ => {}
        }
    }
}
