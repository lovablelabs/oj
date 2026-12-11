use super::*;

pub(crate) fn js(body: impl IntoResponse) -> Response {
    ([(header::CONTENT_TYPE, "text/javascript")], body).into_response()
}

/// oj's own page-wide modules (the HMR client, the refresh runtime and its
/// preamble) under the base, as Vite's `clientPublicPath`
/// (`path.posix.join(base, CLIENT_PUBLIC_PATH)`, importAnalysis.ts): the
/// injected tags and every import of them name one URL, so a page runs one
/// instance of each.
pub(crate) struct OjPublicPaths {
    pub(crate) client: String,
    pub(crate) refresh_runtime: String,
    pub(crate) refresh_preamble: String,
    /// The served runtime, importing the client first: Vite's import analysis
    /// adds `import { injectQuery } from clientPublicPath` for the runtime's
    /// non-literal `import()`, so a preamble-only page (TanStack Start's dev
    /// entry) still gets a full reload when its app graph fails to load.
    pub(crate) refresh_runtime_js: Bytes,
    pub(crate) refresh_preamble_js: Bytes,
    /// `/@react-refresh`, plugin-react's runtime path, which pages written
    /// for Vite import in their preamble: oj's runtime re-exported, so they
    /// share the one instance oj's compiled modules register with.
    pub(crate) react_refresh_js: Bytes,
    /// `/@vite/client`, Vite's client path, which pages written for Vite load
    /// beside the preamble: oj's client re-exported, one instance and socket,
    /// after `/@vite/env`, which Vite's client imports first.
    pub(crate) vite_client_js: Bytes,
    pub(crate) vite_client: String,
    pub(crate) vite_env: String,
}

impl OjPublicPaths {
    pub(crate) fn new(base: Option<&str>) -> Self {
        let at = |path: &str| crate::dev_html::posix_join(&[base.unwrap_or("/"), path]);
        let (client, refresh_runtime) = (at("/@oj/client.js"), at("/@oj/refresh-runtime.js"));
        let refresh_runtime_js = format!("import {client:?};\n{REFRESH_RUNTIME_JS}");
        let refresh_preamble_js = REFRESH_PREAMBLE_JS.replacen(
            "\"/@oj/refresh-runtime.js\"",
            &format!("{refresh_runtime:?}"),
            1,
        );
        let react_refresh_js = format!(
            "export * from {refresh_runtime:?};\nexport {{ default }} from {refresh_runtime:?};\n"
        );
        let (vite_client, vite_env) = (at("/@vite/client"), at("/@vite/env"));
        let vite_client_js = format!("import {vite_env:?};\nexport * from {client:?};\n");
        OjPublicPaths {
            refresh_preamble: at("/@oj/refresh-preamble.js"),
            react_refresh_js: Bytes::from(react_refresh_js),
            vite_client_js: Bytes::from(vite_client_js),
            vite_client,
            vite_env,
            refresh_runtime_js: Bytes::from(refresh_runtime_js),
            refresh_preamble_js: Bytes::from(refresh_preamble_js),
            client,
            refresh_runtime,
        }
    }

    /// Whether an import names one of oj's own modules, with or without the
    /// base: those are served by routes, never module-graph nodes.
    pub(crate) fn owns(&self, url: &str) -> bool {
        url.starts_with("/@oj/")
            || url == self.client
            || url == self.refresh_runtime
            || url == self.refresh_preamble
            || url == self.vite_client
            || url == self.vite_env
    }

    /// Vite's client aliases (`^\/?@vite\/client`, `^\/?@vite\/env`,
    /// config.ts `clientAlias`) for the bare specifiers, which no package
    /// answers: the based dev-server paths.
    pub(crate) fn vite_alias(&self, spec: &str) -> Option<&str> {
        match spec {
            "@vite/client" => Some(&self.vite_client),
            "@vite/env" => Some(&self.vite_env),
            _ => None,
        }
    }
}

pub(crate) async fn serve_client_js(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    // Browsers refetch /@oj/client.js on every reload; the body is fixed for
    // the server's lifetime but for the keepalive interval its watchdog counts
    // on, read as served (it follows `BuiltApp::set_hmr_ping`), so a matching
    // validator saves the transfer.
    let ping_ms = state.hmr_ping_ms.load(std::sync::atomic::Ordering::SeqCst);
    let etag = format!("{}-{ping_ms}\"", state.client_js_etag.trim_end_matches('"'));
    // A 304 needs no body: fill it in only for a page that has none.
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str());
    let body = if fresh {
        Bytes::new()
    } else {
        with_ping(&state.client_js, ping_ms)
    };
    cached_js_response(&headers, etag, body)
}

/// The rendered client with its `__OJ_PING_MS__` filled in (0: no watchdog).
pub(crate) fn with_ping(client_js: &Bytes, ping_ms: u64) -> Bytes {
    let js = String::from_utf8_lossy(client_js);
    Bytes::from(js.replace("__OJ_PING_MS__", &ping_ms.to_string()))
}

/// A cached, immutable-for-this-process JS body: 304 on a matching validator, else the
/// bytes verbatim (the header tuple overwrites the octet-stream type `Bytes` would set).
pub(crate) fn cached_js_response(headers: &HeaderMap, etag: String, body: Bytes) -> Response {
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str())
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
        )
            .into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "text/javascript".to_string()),
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (header::ETAG, etag),
        ],
        body,
    )
        .into_response()
}

/// The path the HMR socket is served at: `server.hmr.path` (made absolute) or
/// oj's `/__ws`.
pub(crate) fn hmr_socket_path(hmr: Option<&oj_config::HmrOptions>) -> String {
    match hmr
        .and_then(|h| h.path.as_deref())
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        Some(p) if p.starts_with('/') => p.to_string(),
        Some(p) => format!("/{p}"),
        None => "/__ws".to_string(),
    }
}

/// Fill the client's `__HMR_*__` / `__WS_TOKEN__` placeholders (Vite's clientInjections):
/// JSON literals, `null` where the config is silent so the client uses the page's location.
pub(crate) fn render_client_js(
    template: &str,
    hmr: Option<&oj_config::HmrOptions>,
    ws_path: &str,
    token: &str,
    forward_console: &serde_json::Value,
) -> String {
    let lit = |v: serde_json::Value| v.to_string();
    let protocol = hmr.and_then(|h| h.protocol.clone());
    let hostname = hmr.and_then(|h| h.host.clone());
    // Vite: `ws.clientPort -> ws.port -> the page's port`; oj's socket shares the
    // dev server port, so only clientPort (browser-facing, behind a proxy) moves the dial.
    let port = hmr.and_then(|h| h.client_port);
    let overlay = hmr.and_then(|h| h.overlay).unwrap_or(true);
    template
        .replace("__HMR_PROTOCOL__", &lit(protocol.into()))
        .replace("__HMR_HOSTNAME__", &lit(hostname.into()))
        .replace("__HMR_PORT__", &lit(port.into()))
        .replace("__HMR_PATH__", &lit(ws_path.into()))
        .replace("__HMR_ENABLE_OVERLAY__", &lit(overlay.into()))
        .replace("__WS_TOKEN__", &lit(token.into()))
        .replace("__FORWARD_CONSOLE__", &forward_console.to_string())
}

/// Vite 8's `server.forwardConsole` resolution (resolveForwardConsoleOptions):
/// the config value wins, then the OJ_FORWARD_CONSOLE env override, and unset
/// it defaults on only under an AI-agent environment (Vite's determineAgent;
/// oj also counts its editor-driven gate, OJ_HMR_GATE / LOVABLE_DEV_SERVER).
pub(crate) fn resolve_forward_console(
    config: Option<&serde_json::Value>,
    knobs: &oj_env::Knobs,
    log_requested: bool,
) -> serde_json::Value {
    // `--forward-console-log` asks for the events: on, over the config and
    // the env override alike (an extracted config carries Vite's own default,
    // which cannot be told from a setting), keeping the levels a config names.
    if log_requested {
        let levels = config
            .and_then(|c| c.get("logLevels"))
            .filter(|l| l.as_array().is_some_and(|levels| !levels.is_empty()))
            .cloned()
            .unwrap_or_else(|| serde_json::json!(["error", "warn"]));
        return serde_json::json!({
            "enabled": true, "unhandledErrors": true, "logLevels": levels,
        });
    }
    let setting = config
        .cloned()
        .or(knobs.forward_console.map(serde_json::Value::Bool))
        .unwrap_or(serde_json::Value::Bool(knobs.agent_env || knobs.hmr_gate));
    match setting {
        serde_json::Value::Bool(true) => serde_json::json!({
            "enabled": true, "unhandledErrors": true, "logLevels": ["error", "warn"],
        }),
        v if v.is_object() => {
            let unhandled = v
                .get("unhandledErrors")
                .and_then(|b| b.as_bool())
                .unwrap_or(true);
            let levels = v
                .get("logLevels")
                .filter(|l| l.is_array())
                .cloned()
                .unwrap_or_else(|| serde_json::json!([]));
            let named = levels.as_array().map(Vec::len).unwrap_or(0);
            serde_json::json!({
                "enabled": unhandled || named > 0,
                "unhandledErrors": unhandled,
                "logLevels": levels,
            })
        }
        _ => serde_json::json!({
            "enabled": false, "unhandledErrors": false, "logLevels": [],
        }),
    }
}

/// A fresh random token for this process (Vite: `crypto.randomBytes(9)` base64url).
/// The OS's random source, with a hash of process-unique state as the
/// fallback. Not rustls' provider: aws-lc runs its self-tests on first use,
/// some 35 ms on the thread that is about to bind the listener, for 16 bytes.
pub(crate) fn new_ws_token() -> String {
    let mut bytes = [0u8; 16];
    let filled = getrandom::fill(&mut bytes).is_ok();
    if !filled {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = format!("{}:{nanos}:{:p}", std::process::id(), &bytes);
        bytes.copy_from_slice(&blake3::hash(seed.as_bytes()).as_bytes()[..16]);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Vite's ws `shouldHandle`: a request carrying `Origin` (a browser) must present the
/// token; Origin-less clients could already make plain HTTP requests, so they pass.
pub(crate) fn ws_token_rejected(
    check: bool,
    token: &str,
    headers: &HeaderMap,
    query: Option<&str>,
) -> bool {
    if !check || !headers.contains_key(header::ORIGIN) {
        return false;
    }
    !query.is_some_and(|q| {
        q.split('&')
            .any(|kv| kv.strip_prefix("token=") == Some(token))
    })
}

// An SSR module carries its source map inline: the runner maps stack frames
// through it back to the original file (Vite's ssrFixStacktrace).
pub(crate) fn with_inline_map(code: String, map_json: Option<String>) -> String {
    match map_json {
        Some(map) => format!(
            "{code}\n//# sourceMappingURL={}\n",
            oj_compiler::map_json_to_data_url(&map)
        ),
        None => code,
    }
}
