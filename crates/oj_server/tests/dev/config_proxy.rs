//! `server.proxy` from vite.config is adopted and forwards matching requests
//! to the target with the original path, like Vite's proxy middleware.

use crate::App;

/// An upstream that echoes the request path, an `x-dev-key` header when
/// one came, and the Host it was sent when asked (`x-echo-host`).
async fn backend() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(
        |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
            let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
            let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
            let mut out = format!("BACKEND:{path}");
            if let Some(key) = text("x-dev-key") {
                out.push_str(&format!(";key={key}"));
            }
            if text("x-echo-host").is_some() {
                out.push_str(&format!(";host={}", text("host").unwrap_or("")));
            }
            out
        },
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn vite_config_proxy_forwards_to_the_backend() {
    let port = backend().await;
    // 127.0.0.1, not localhost: the backend binds IPv4 only.
    let config = format!(
        "export default {{ server: {{ proxy: {{ \"/api\": \"http://127.0.0.1:{port}\" }} }}, worker: {{ format: \"es\" }} }};\n"
    );
    let app = App::new(&[
        ("package.json", r#"{"name":"proxy-app","version":"1.0.0"}"#),
        ("vite.config.mjs", &config),
        (
            "index.html",
            "<!doctype html><html><head><title>t</title></head><body>hi</body></html>",
        ),
    ]);
    let server = app.serve().await;

    // What `oj dev` prints as "proxy: /api".
    assert_eq!(
        server.built.proxy_prefixes,
        vec!["/api".to_string()],
        "oj did not adopt vite.config server.proxy"
    );
    let body = server.text("/api/hello").await;
    assert_eq!(body, "BACKEND:/api/hello", "proxy did not forward");
}

fn proxy_app(name: &str, config: &str) -> App {
    App::new(&[
        (
            "package.json",
            &format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
        ),
        ("vite.config.mjs", config),
        (
            "index.html",
            "<!doctype html><html><head><title>t</title></head><body>hi</body></html>",
        ),
    ])
}

// A plain entry needs nothing a JS engine runs: the built-in proxy serves it
// and the plugin host goes, as it goes for a config with no active plugin.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_entry_keeps_no_plugin_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", changeOrigin: true }} }} }} }};\n"
    );
    let server = proxy_app("plain-proxy-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_none(),
        "a plain server.proxy entry kept the plugin host"
    );
    assert_eq!(server.text("/api/hello").await, "BACKEND:/api/hello");
}

// http-proxy's `headers` is set on every request to the target.
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_s_headers_are_sent_to_the_target() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"k1\" }} }} }} }} }};\n"
    );
    let server = proxy_app("headers-proxy-app", &config).serve().await;
    assert!(server.built.plugin_host.is_none());
    assert_eq!(server.text("/api/x").await, "BACKEND:/api/x;key=k1");
}

// A function option cannot cross from the config: the entry runs on the
// plugin host, which stays for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_function_rewrite_keeps_the_plugin_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", rewrite: (p) => p.replace(/^\\/api/, \"\") }} }} }} }};\n"
    );
    let server = proxy_app("rewrite-proxy-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_some(),
        "a function rewrite needs the plugin host"
    );
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/hello").await, "BACKEND:/hello");
}

// http-proxy takes a URL or `{ protocol, host, port }` target, which the
// config cannot carry as written: the host runs the entry.
#[tokio::test(flavor = "multi_thread")]
async fn a_url_target_keeps_the_plugin_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: new URL(\"http://127.0.0.1:{port}\"), changeOrigin: true }} }} }} }};\n"
    );
    let server = proxy_app("url-target-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_some(),
        "a URL target needs the plugin host"
    );
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/hello").await, "BACKEND:/api/hello");
}

// Vite's proxy `bypass` returning a path serves that path locally, through
// the normal routes. The fallback past the routes once restored the
// browser's URL wholesale (undoing a base strip), which undid the bypass
// rewrite too and served the SPA page instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_bypass_path_serves_that_path() {
    let port = backend().await;
    let config = format!(
        "export default {{ server: {{ proxy: {{ \"/byp\": {{ target: \"http://127.0.0.1:{port}\", \
         bypass: (req) => (req.url === \"/byp/local\" ? \"/served.html\" : undefined) }} }} }} }};\n"
    );
    let app = App::new(&[
        ("package.json", r#"{"name":"bypass-app","version":"1.0.0"}"#),
        ("vite.config.mjs", &config),
        (
            "index.html",
            "<!doctype html><html><head><title>t</title></head><body>home</body></html>",
        ),
        (
            "served.html",
            "<!doctype html><html><head><title>t</title></head><body>SERVED-LOCALLY</body></html>",
        ),
    ]);
    let server = app.serve().await;
    assert!(
        server.built.plugin_host.is_some(),
        "bypass runs on the host"
    );
    crate::plugin_middleware::middleware_ready(&server).await;
    let page = server.text("/byp/local").await;
    assert!(page.contains("SERVED-LOCALLY"), "{page}");
    assert_eq!(server.text("/byp/other").await, "BACKEND:/byp/other");
}

// http-proxy's `headers` reach the target through the plugin host too: an
// entry its function rewrite keeps on the host sends them from there.
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_s_headers_reach_the_target_through_the_plugin_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", \
         rewrite: (p) => p.replace(/^\\/api/, \"\"), headers: {{ \"x-dev-key\": \"k2\" }} }} }} }} }};\n"
    );
    let server = proxy_app("hosted-headers-app", &config).serve().await;
    assert!(server.built.plugin_host.is_some());
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/hello").await, "BACKEND:/hello;key=k2");
}

// Vite takes the first matching context in the config's order, and so does
// oj, which keeps that order: a longer prefix written later does not win.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_matching_context_wins_as_in_vite() {
    let port = backend().await;
    let entry = |key: &str| {
        format!(
            "{{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"{key}\" }} }}"
        )
    };
    let short_first = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {}, \"/api/v2\": {} }} }} }};\n",
        entry("short"),
        entry("long")
    );
    let server = proxy_app("order-short-first", &short_first).serve().await;
    assert!(server.built.plugin_host.is_none());
    assert_eq!(
        server.text("/api/v2/x").await,
        "BACKEND:/api/v2/x;key=short"
    );

    let long_first = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api/v2\": {}, \"/api\": {} }} }} }};\n",
        entry("long"),
        entry("short")
    );
    let server = proxy_app("order-long-first", &long_first).serve().await;
    assert_eq!(server.text("/api/v2/x").await, "BACKEND:/api/v2/x;key=long");
    assert_eq!(server.text("/api/x").await, "BACKEND:/api/x;key=short");
}

// A `^` context oj's regex engine compiles is served natively, matched
// against path and query as Vite matches it.
#[tokio::test(flavor = "multi_thread")]
async fn a_regex_context_the_engine_compiles_keeps_no_plugin_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"^/api/[^/?]+\\\\.json(\\\\?|$)\": \"http://127.0.0.1:{port}\" }} }} }};\n"
    );
    let server = proxy_app("regex-proxy-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_none(),
        "a compilable regex context kept the host"
    );
    assert_eq!(
        server.text("/api/x.json?v=1").await,
        "BACKEND:/api/x.json?v=1"
    );
    let res = server.get("/api/x.txt").await;
    assert_eq!(
        res.status, 404,
        "a path off the regex reached the backend: {}",
        res.body
    );
}

// A `^` context the engine cannot compile (a lookahead) keeps the host,
// whose JS regex matches it: the built-in proxy passes the request on, no
// route claims it, and the host's middleware gets it.
#[tokio::test(flavor = "multi_thread")]
async fn a_regex_context_the_engine_cannot_compile_keeps_the_plugin_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"^/api(?=/)\": \"http://127.0.0.1:{port}\" }} }} }};\n"
    );
    let server = proxy_app("lookahead-proxy-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_some(),
        "an uncompilable regex context needs the host"
    );
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/hello").await, "BACKEND:/api/hello");
}

// An http-proxy option the entry does not carry (`auth`), or a target named
// by `hostname`, keeps the host, which runs the entry from the app's config.
#[tokio::test(flavor = "multi_thread")]
async fn an_option_the_entry_does_not_carry_keeps_the_plugin_host() {
    let port = backend().await;
    for (name, entry) in [
        (
            "auth-proxy-app",
            format!("{{ target: \"http://127.0.0.1:{port}\", auth: \"u:p\" }}"),
        ),
        (
            "hostname-target-app",
            format!("{{ target: {{ hostname: \"127.0.0.1\", port: {port} }} }}"),
        ),
    ] {
        let config = format!(
            "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {entry} }} }} }};\n"
        );
        let server = proxy_app(name, &config).serve().await;
        assert!(server.built.plugin_host.is_some(), "{name}: the host went");
        crate::plugin_middleware::middleware_ready(&server).await;
        assert_eq!(
            server.text("/api/hello").await,
            "BACKEND:/api/hello",
            "{name}"
        );
    }
}

/// A WebSocket upstream whose first frame is the `x-dev-key` it was sent.
async fn ws_backend() -> u16 {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(
        |ws: WebSocketUpgrade, headers: axum::http::HeaderMap| async move {
            let key = headers
                .get("x-dev-key")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("none")
                .to_string();
            ws.on_upgrade(move |mut socket| async move {
                let _ = socket.send(Message::Text(key.into())).await;
            })
        },
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

// http-proxy sets an entry's `headers` on the upgrade too.
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_s_headers_are_sent_on_a_websocket_upgrade() {
    let port = ws_backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/socket\": {{ target: \"ws://127.0.0.1:{port}\", ws: true, \
         headers: {{ \"x-dev-key\": \"k3\" }} }} }} }} }};\n"
    );
    let server = proxy_app("ws-headers-app", &config).serve().await;
    assert!(server.built.plugin_host.is_none());
    let listening = server.listen().await;
    let (mut ws, _) = crate::listen::ws(listening.addr, "/socket/x", None).await;
    let frame = crate::listen::next_text_within(&mut ws, std::time::Duration::from_secs(5)).await;
    assert_eq!(frame.as_deref(), Some("k3"));
}

// `changeOrigin` sets the target's Host over an entry header of that name,
// as http-proxy orders it; without it the entry's Host is sent. A header
// name http cannot carry is skipped, the rest still set.
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_s_host_header_yields_to_change_origin() {
    let port = backend().await;
    for (name, change_origin, host) in [
        (
            "entry-host-change-origin",
            true,
            format!("127.0.0.1:{port}"),
        ),
        ("entry-host-kept", false, "named.test".to_string()),
    ] {
        let config = format!(
            "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", \
             changeOrigin: {change_origin}, headers: {{ host: \"named.test\", \"x-echo-host\": \"1\", \
             \"bad name\": \"x\", \"x-dev-key\": \"ok\" }} }} }} }} }};\n"
        );
        let server = proxy_app(name, &config).serve().await;
        assert!(server.built.plugin_host.is_none(), "{name}");
        assert_eq!(
            server.text("/api/x").await,
            format!("BACKEND:/api/x;key=ok;host={host}"),
            "{name}"
        );
    }
}

// A host kept for a sibling entry proxies the plain entries too, their
// `headers` included: an entry behaves the same either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_sibling_of_a_hosted_entry_keeps_its_headers_on_the_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \
         \"/api\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"plain\" }} }}, \
         \"/other\": {{ target: \"http://127.0.0.1:{port}\", rewrite: (p) => p.replace(/^\\/other/, \"/o\") }} }} }} }};\n"
    );
    let server = proxy_app("hosted-sibling-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_some(),
        "the sibling's rewrite needs the host"
    );
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/x").await, "BACKEND:/api/x;key=plain");
    assert_eq!(server.text("/other/x").await, "BACKEND:/o/x");
}

// A `^` context written before a prefix takes a url both match, and the
// prefix takes the rest, with no host.
#[tokio::test(flavor = "multi_thread")]
async fn a_regex_context_written_first_wins_over_a_later_prefix() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \
         \"^/api/[^/?]+\\\\.json(\\\\?|$)\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"rx\" }} }}, \
         \"/api\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"prefix\" }} }} }} }} }};\n"
    );
    let server = proxy_app("regex-first-app", &config).serve().await;
    assert!(server.built.plugin_host.is_none());
    assert_eq!(
        server.text("/api/x.json?v=1").await,
        "BACKEND:/api/x.json?v=1;key=rx"
    );
    assert_eq!(
        server.text("/api/x.txt").await,
        "BACKEND:/api/x.txt;key=prefix"
    );
}

// A `{from, to}` rewrite is the built-in proxy's own form: no host.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_rewrite_keeps_no_plugin_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", \
         rewrite: {{ from: \"^/api\", to: \"\" }} }} }} }} }};\n"
    );
    let server = proxy_app("object-rewrite-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_none(),
        "a {{from, to}} rewrite kept the host"
    );
    assert_eq!(server.text("/api/hello").await, "BACKEND:/hello");
}

// An oj config's `server.proxy` keeps its order too (the same map).
#[tokio::test(flavor = "multi_thread")]
async fn an_oj_config_s_proxy_keeps_the_order_written() {
    let port = backend().await;
    let config = format!(
        "export default {{ server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"short\" }} }}, \
         \"/api/v2\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"long\" }} }} }} }} }};\n"
    );
    let app = crate::App::new(&[
        (
            "package.json",
            r#"{"name":"oj-config-order","version":"1.0.0"}"#,
        ),
        ("oj.config.mjs", &config),
        (
            "index.html",
            "<!doctype html><html><head><title>t</title></head><body>hi</body></html>",
        ),
    ]);
    let server = app.serve().await;
    assert_eq!(
        server.built.proxy_prefixes,
        vec!["/api".to_string(), "/api/v2".to_string()]
    );
    assert_eq!(
        server.text("/api/v2/x").await,
        "BACKEND:/api/v2/x;key=short"
    );
}

// A url an uncompilable regex written first would take is the host's to
// route, not a later prefix's: with a host, every matched request is
// delegated and matched again there, in JS.
#[tokio::test(flavor = "multi_thread")]
async fn an_uncompilable_regex_written_first_still_takes_its_urls_on_the_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \
         \"^/api(?=/)\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"rx\" }} }}, \
         \"/api\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"prefix\" }} }} }} }} }};\n"
    );
    let server = proxy_app("lookahead-first-app", &config).serve().await;
    assert!(server.built.plugin_host.is_some());
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/x").await, "BACKEND:/api/x;key=rx");
    assert_eq!(server.text("/api").await, "BACKEND:/api;key=prefix");
}

// A `{from, to}` rewrite runs as the host runs it, `from` a regex over
// path and query and `to` a JS replacement; one the engine cannot compile
// keeps the host, which applies it.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_rewrite_is_a_regex_with_a_js_replacement() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", \
         rewrite: {{ from: \"^/api/(v[0-9]+)/\", to: \"/$1-\" }} }} }} }} }};\n"
    );
    let server = proxy_app("regex-rewrite-app", &config).serve().await;
    assert!(server.built.plugin_host.is_none());
    assert_eq!(server.text("/api/v2/x?q=1").await, "BACKEND:/v2-x?q=1");

    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", \
         rewrite: {{ from: \"^/api(?=/)\", to: \"\" }} }} }} }} }};\n"
    );
    let server = proxy_app("lookahead-rewrite-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_some(),
        "a rewrite the engine cannot compile needs the host"
    );
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/hello").await, "BACKEND:/hello");
}

// A target with a path has it prepended (http-proxy's `prependPath`).
#[tokio::test(flavor = "multi_thread")]
async fn a_target_s_path_is_prepended() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": \"http://127.0.0.1:{port}/base/\" }} }} }};\n"
    );
    let server = proxy_app("base-path-app", &config).serve().await;
    assert!(server.built.plugin_host.is_none());
    assert_eq!(server.text("/api/x?y=1").await, "BACKEND:/base/api/x?y=1");
}

// An entry whose target the config cannot name (a socket path) is the
// host's alone: it is off the built-in table, and its plain sibling is
// served through the host as any sibling is.
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_path_target_is_left_to_the_host() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \
         \"/sock\": {{ target: {{ socketPath: \"/nonexistent/x.sock\" }}, ws: true }}, \
         \"/api\": \"http://127.0.0.1:{port}\" }} }} }};\n"
    );
    let server = proxy_app("socket-path-app", &config).serve().await;
    assert!(
        server.built.plugin_host.is_some(),
        "a socket path target needs the host"
    );
    assert_eq!(server.built.proxy_prefixes, vec!["/api".to_string()]);
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(server.text("/api/x").await, "BACKEND:/api/x");
}

/// A dev server with `extra` as the launcher's entries (`OJ_SERVER_PROXY`).
async fn serve_with_launcher_entries(app: &App, extra: &str) -> crate::Server {
    let mut dev = app.dev();
    dev.extra_proxy = Some(oj_server::parse_server_proxy(extra).unwrap());
    crate::serve(dev).await
}

// A launcher's entries are served ahead of the config's, with their headers,
// the config's own still served after them; none of it keeps a plugin host.
#[tokio::test(flavor = "multi_thread")]
async fn a_launcher_s_entries_come_ahead_of_the_config_s() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"config\" }} }} }} }} }};\n"
    );
    let app = proxy_app("launcher-entries-app", &config);
    let extra = format!(
        r#"{{"/api/assets/": {{"target": "http://127.0.0.1:{port}", "changeOrigin": true, "headers": {{"x-dev-key": "launcher"}}}}, "/files": "http://127.0.0.1:{port}"}}"#
    );
    let server = serve_with_launcher_entries(&app, &extra).await;
    assert!(server.built.plugin_host.is_none());
    assert_eq!(
        server.built.proxy_prefixes,
        vec!["/api/assets/", "/files", "/api"]
    );
    assert_eq!(
        server.text("/api/assets/a.png?w=1").await,
        "BACKEND:/api/assets/a.png?w=1;key=launcher"
    );
    assert_eq!(server.text("/api/x").await, "BACKEND:/api/x;key=config");
    assert_eq!(server.text("/files/a").await, "BACKEND:/files/a");
}

// The launcher's entry for a context the config also names is the one
// served: the first match wins, and the launcher's come first.
#[tokio::test(flavor = "multi_thread")]
async fn a_launcher_s_entry_wins_over_the_config_s_for_the_same_context() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{port}\", headers: {{ \"x-dev-key\": \"config\" }} }} }} }} }};\n"
    );
    let app = proxy_app("launcher-same-context-app", &config);
    let extra = format!(
        r#"{{"/api": {{"target": "http://127.0.0.1:{port}", "headers": {{"x-dev-key": "launcher"}}}}}}"#
    );
    let server = serve_with_launcher_entries(&app, &extra).await;
    assert_eq!(server.text("/api/x").await, "BACKEND:/api/x;key=launcher");
}

// A launcher's entry is the built-in proxy's whatever the config runs: a
// plugin host kept for the config's own entries has no entry for it, so the
// request is forwarded here, not handed to the host.
#[tokio::test(flavor = "multi_thread")]
async fn a_launcher_s_entry_is_served_directly_beside_a_hosted_one() {
    let port = backend().await;
    let config = format!(
        "export default {{ plugins: [], server: {{ proxy: {{ \"/other\": {{ target: \"http://127.0.0.1:{port}\", rewrite: (p) => p.replace(/^\\/other/, \"/o\") }} }} }} }};\n"
    );
    let app = proxy_app("launcher-beside-host-app", &config);
    let extra = format!(
        r#"{{"/assets/": {{"target": "http://127.0.0.1:{port}", "headers": {{"x-dev-key": "launcher"}}}}}}"#
    );
    let server = serve_with_launcher_entries(&app, &extra).await;
    assert!(
        server.built.plugin_host.is_some(),
        "the config's rewrite needs the host"
    );
    crate::plugin_middleware::middleware_ready(&server).await;
    assert_eq!(
        server.text("/assets/x").await,
        "BACKEND:/assets/x;key=launcher"
    );
    assert_eq!(server.text("/other/x").await, "BACKEND:/o/x");
}

// A config with no proxy of its own and no plugin: the launcher's entries
// alone, served with no host.
#[tokio::test(flavor = "multi_thread")]
async fn a_launcher_s_entries_need_no_config_proxy() {
    let port = backend().await;
    let app = proxy_app("launcher-only-app", "export default { plugins: [] };\n");
    let extra = format!(r#"{{"/assets/": "http://127.0.0.1:{port}"}}"#);
    let server = serve_with_launcher_entries(&app, &extra).await;
    assert!(server.built.plugin_host.is_none());
    assert_eq!(server.built.proxy_prefixes, vec!["/assets/"]);
    assert_eq!(server.text("/assets/x").await, "BACKEND:/assets/x");
    // The page is still the app's.
    assert!(server.text("/").await.contains("<!doctype html>"));
}
