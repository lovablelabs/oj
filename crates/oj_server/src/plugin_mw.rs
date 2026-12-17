use super::*;

#[cfg(test)]
#[path = "plugin_mw_tests.rs"]
mod tests;

/// An unclaimed request to the plugin middleware server, through the same
/// loopback hop as every other: the browser's Host as `x-oj-host` (the
/// middleware server restores `req.headers.host` from it), and the reply,
/// redirects included, back as written.
pub(crate) async fn forward_to_plugin_middleware(
    state: &ServerState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Vec<u8>,
) -> Forwarded {
    let Some(port) = state.plugin_serve.mw_port() else {
        return Forwarded::FellThrough { rewritten: None };
    };
    // A request the plugin host itself handed to oj, having walked its
    // stack for it already: oj's own routing answers or misses, and the
    // stack is not offered it a second time.
    if from_plugin_host(headers) {
        return Forwarded::FellThrough { rewritten: None };
    }
    let pq = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(uri.path());
    let body = (!body.is_empty()).then_some(body);
    forward_to_plugin_mw(port, method.as_str(), pq, headers, body).await
}

/// A client for a hop that forwards the browser's request (the loopback
/// services, `server.proxy`). Vite has no such hop for plugin middleware
/// (connect writes the reply itself) and its proxy keeps http-proxy's
/// `followRedirects: false`, so a redirect and its `Set-Cookie` headers reach
/// the browser, which follows it with its own cookies. Following it here
/// would serve the destination under the requested URL.
pub(crate) fn browser_hop_client(accept_invalid_certs: bool) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(accept_invalid_certs)
        .build()
        .expect("browser hop client")
}

/// A reqwest reply as a streamed axum Response, minus TE/CL (Vite pipes it):
/// TanStack Start streams dehydrated data into the HTML; buffering breaks
/// progressive hydration.
pub(crate) fn stream_reqwest_response(resp: reqwest::Response) -> Response {
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let mut response = Response::new(Body::from_stream(resp.bytes_stream()));
    *response.status_mut() = status;
    for (name, value) in resp_headers.iter() {
        if name == header::TRANSFER_ENCODING || name == header::CONTENT_LENGTH {
            continue;
        }
        response.headers_mut().append(name, value.clone());
    }
    response
}

// Tell the plugin middleware server that files changed so it can invalidate
// module graphs and send HMR; type is "update" | "create" | "delete".
// Returns whether a runner-backed graph matched one of the changes; a host
// that cannot tell (an error reply, an unreachable host, a null count) reads
// as true, so the caller's reload decision only ever errs toward reloading.
pub async fn notify_plugin_mw_invalidate(port: u16, changes: &[(String, &'static str)]) -> bool {
    let client = plugin_mw_client();
    let changes: Vec<serde_json::Value> = changes
        .iter()
        .map(|(path, kind)| serde_json::json!({ "path": path, "type": kind }))
        .collect();
    let body = serde_json::json!({ "changes": changes }).to_string();
    let resp = client
        .post(format!("http://127.0.0.1:{port}/__oj_invalidate"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await;
    let Ok(resp) = resp else { return true };
    let Ok(body) = resp.bytes().await else {
        return true;
    };
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return true;
    };
    match parsed.get("matched") {
        Some(serde_json::Value::Number(n)) => n.as_u64().map(|n| n > 0).unwrap_or(true),
        _ => true,
    }
}

pub(crate) fn plugin_mw_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    // Bounded: the settled-batch call blocks the watcher thread, and a hung
    // hotUpdate hook must not freeze rebuilds for the session.
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default()
    })
}

/// Full resync: invalidate every runner-backed DevEnvironment's graph and
/// full-reload, bypassing per-change dedup; sent on late activation to cover
/// edits made while the middleware path was down. Returns whether the ENQUEUE
/// was acked (202 semantics, ack means "queued" never "ran"): the host pushes
/// `{ ojResyncDone }` when the resync EXECUTES, and only that completion
/// justifies a "resynced" claim ([`await_resync_completion`]).
pub async fn notify_plugin_mw_resync(port: u16) -> bool {
    match plugin_mw_client()
        .post(format!("http://127.0.0.1:{port}/__oj_invalidate"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(r#"{"resync":true}"#)
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

/// [`notify_plugin_mw_resync`] with backed-off retries: the host coalesces
/// duplicate resyncs, so retrying never stacks full-reloads; `false` after the
/// last attempt makes the caller warn instead of logging success.
pub async fn resync_plugin_mw_with_retry(port: u16) -> bool {
    for delay in [
        std::time::Duration::ZERO,
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(750),
    ] {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if notify_plugin_mw_resync(port).await {
            return true;
        }
    }
    false
}

/// Wait, bounded, for `{ ojResyncDone }` to pass the pre-enqueue `baseline`;
/// a completion racing ahead is never missed, one push may answer coalesced enqueues.
pub async fn await_resync_completion(
    done: &mut tokio::sync::watch::Receiver<u64>,
    baseline: u64,
    bound: std::time::Duration,
) -> bool {
    tokio::time::timeout(bound, async {
        loop {
            if *done.borrow_and_update() > baseline {
                return true;
            }
            if done.changed().await.is_err() {
                return false;
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// Proxy one request to a loopback service and stream the response back
/// (buffering breaks progressive hydration); Host travels as `x-oj-host`.
pub async fn proxy_to_loopback(
    port: u16,
    method: &str,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Option<Vec<u8>>,
) -> Result<Response, String> {
    proxy_to_loopback_streaming(port, method, path_and_query, headers, body.map(Body::from)).await
}

/// Headers forwarded to a loopback service: hyper writes the loopback `Host`
/// itself, so the browser's `Host` travels as `x-oj-host` (first value only,
/// Node semantics). A proxy's `x-forwarded-host` passes through untouched as
/// under Vite; duplicating it made Node join values into an unparseable URL.
/// The browser's connection travels the same way, as `x-oj-remote-address`
/// and `x-oj-encrypted`: the middleware server puts them back on
/// `req.socket`, where Vite's plugins (and http-proxy's `xfwd`) read them.
/// Incoming `x-oj-*` copies are dropped so a client cannot spoof them.
pub fn loopback_request_headers(
    headers: &HeaderMap,
) -> Vec<(header::HeaderName, header::HeaderValue)> {
    let mut out = Vec::with_capacity(headers.len() + 3);
    if let Some(host) = headers.get(header::HOST) {
        out.push((header::HeaderName::from_static("x-oj-host"), host.clone()));
    }
    if let Some(conn) = crate::tls::client_conn() {
        if let Ok(ip) = header::HeaderValue::from_str(&conn.addr.ip().to_string()) {
            out.push((header::HeaderName::from_static(REMOTE_ADDRESS), ip));
        }
        if conn.encrypted {
            out.push((
                header::HeaderName::from_static(ENCRYPTED),
                header::HeaderValue::from_static("1"),
            ));
        }
    }
    for (name, value) in headers.iter() {
        if name == header::HOST || is_loopback_private(name.as_str()) {
            continue;
        }
        out.push((name.clone(), value.clone()));
    }
    out
}

const REMOTE_ADDRESS: &str = "x-oj-remote-address";
const ENCRYPTED: &str = "x-oj-encrypted";

/// The headers only oj's loopback hop may set.
pub fn is_loopback_private(name: &str) -> bool {
    matches!(
        name,
        "x-oj-host" | REMOTE_ADDRESS | ENCRYPTED | "x-oj-plugin-host-origin" | PUBLIC_HIT
    )
}

/// oj's word to the host that it holds the `public/` file a document url
/// names (see the host's stand-in for Vite's public middleware): added
/// after the client's copies are dropped, by [`forward_get_to_plugin_mw_marked`].
pub const PUBLIC_HIT: &str = "x-oj-public-hit";

/// `proxy_to_loopback` with the request body streamed through as it arrives
/// (Vite pipes `req` into the app; an upload is never held whole in memory).
pub async fn proxy_to_loopback_streaming(
    port: u16,
    method: &str,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Option<Body>,
) -> Result<Response, String> {
    proxy_to_loopback_marked(port, method, path_and_query, headers, body, &[]).await
}

/// [`proxy_to_loopback_streaming`] with oj's own hop headers (`extra`) put
/// on after the browser's copies of them are dropped.
async fn proxy_to_loopback_marked(
    port: u16,
    method: &str,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Option<Body>,
    extra: &[(&'static str, &'static str)],
) -> Result<Response, String> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = CLIENT.get_or_init(|| browser_hop_client(false));
    let target = format!("http://127.0.0.1:{port}{path_and_query}");
    let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut out = client.request(m, &target);
    for (name, value) in loopback_request_headers(headers) {
        out = out.header(name, value);
    }
    for (name, value) in extra {
        out = out.header(*name, *value);
    }
    if let Some(b) = body {
        out = out.body(reqwest::Body::wrap_stream(b.into_data_stream()));
    }
    let resp = out.send().await.map_err(|e| e.to_string())?;
    Ok(stream_reqwest_response(resp))
}

/// What the plugin middleware made of a request nothing in oj claimed.
pub enum Forwarded {
    /// A middleware answered it.
    Answered(Response),
    /// No middleware answered it. One may have rewritten `req.url` before
    /// its `next()`, as a plugin mapping a clean route to its HTML entry
    /// does; under Vite the middlewares after it (static files, the HTML
    /// fallback, the index page) serve that url, so it comes back here for
    /// oj's own routing to serve. An unchanged url is `None`.
    FellThrough { rewritten: Option<Uri> },
}

/// Whether the plugin host handed oj this request itself, at the place of
/// Vite's own middlewares in its stack: its mark carries the value announced
/// to it with the listener, which no client of the dev server knows.
pub fn from_plugin_host(headers: &HeaderMap) -> bool {
    headers
        .get("x-oj-plugin-host-origin")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == crate::plugins::plugin_host_origin_token())
}

/// The url a fall-through left in `req.url` when a middleware changed it:
/// origin-form only, since an absolute or protocol-relative url (a proxy
/// `bypass` may return one) must never reach native routing.
pub fn rewritten_url(headers: &HeaderMap, asked: &str) -> Option<Uri> {
    headers
        .get("x-oj-rewritten-url")
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.starts_with('/') && !s.starts_with("//") && *s != asked)
        .and_then(|s| s.parse::<Uri>().ok())
}

pub async fn forward_to_plugin_mw(
    port: u16,
    method: &str,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Option<Vec<u8>>,
) -> Forwarded {
    let Ok(response) = proxy_to_loopback(port, method, path_and_query, headers, body).await else {
        return Forwarded::FellThrough { rewritten: None };
    };
    if response.headers().contains_key("x-oj-fallthrough") {
        return Forwarded::FellThrough {
            rewritten: rewritten_url(response.headers(), path_and_query),
        };
    }
    Forwarded::Answered(response)
}

pub async fn forward_get_to_plugin_mw(
    port: u16,
    path_and_query: &str,
    headers: &HeaderMap,
) -> Forwarded {
    forward_to_plugin_mw(port, "GET", path_and_query, headers, None).await
}

/// [`forward_get_to_plugin_mw`] for a document url that names a file under
/// `public/` (`public_hit`): the host's stand-in for Vite's public
/// middleware ends the walk there, ahead of the post-hook middlewares, as
/// Vite serves the file there.
pub async fn forward_get_to_plugin_mw_marked(
    port: u16,
    path_and_query: &str,
    headers: &HeaderMap,
    public_hit: bool,
) -> Forwarded {
    let extra: &[(&str, &str)] = if public_hit {
        &[(PUBLIC_HIT, "1")]
    } else {
        &[]
    };
    let Ok(response) =
        proxy_to_loopback_marked(port, "GET", path_and_query, headers, None, extra).await
    else {
        return Forwarded::FellThrough { rewritten: None };
    };
    if response.headers().contains_key("x-oj-fallthrough") {
        return Forwarded::FellThrough {
            rewritten: rewritten_url(response.headers(), path_and_query),
        };
    }
    Forwarded::Answered(response)
}
