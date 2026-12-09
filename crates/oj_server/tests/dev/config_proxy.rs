//! `server.proxy` from vite.config is adopted and forwards matching requests
//! to the target with the original path, like Vite's proxy middleware.

use crate::App;

/// An upstream that echoes the request path, and an `x-dev-key` header when
/// one came.
async fn backend() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(
        |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
            let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
            match headers.get("x-dev-key").and_then(|v| v.to_str().ok()) {
                Some(key) => format!("BACKEND:{path};key={key}"),
                None => format!("BACKEND:{path}"),
            }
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
