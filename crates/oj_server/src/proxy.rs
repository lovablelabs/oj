use super::*;
use futures_util::{SinkExt, StreamExt};

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod tests;
use tokio_tungstenite::tungstenite as ts;

/// Delegate a matched request to the Vite-shaped proxy in the plugin host. On
/// `x-oj-fallthrough`, re-route the (possibly rewritten) url natively, bodyless.
pub(crate) async fn delegate_to_node_proxy(
    next: axum::middleware::Next,
    port: u16,
    req: axum::extract::Request,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let method = parts.method.as_str().to_string();
    let pq = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string());
    let resp = match proxy_to_loopback_streaming(port, &method, &pq, &parts.headers, Some(body))
        .await
    {
        Ok(resp) => resp,
        Err(e) => return bad_gateway(format!("oj proxy delegation to plugin host failed: {e}")),
    };
    if !resp.headers().contains_key("x-oj-fallthrough") {
        return resp;
    }
    // Re-route only origin-form paths; an absolute or
    // protocol-relative bypass URL must never hit native routing.
    if let Some(uri) = rewritten_url(resp.headers(), &pq) {
        parts.uri = uri;
    }
    next.run(axum::extract::Request::from_parts(parts, Body::empty()))
        .await
}

fn bad_gateway(msg: String) -> Response {
    (StatusCode::BAD_GATEWAY, msg).into_response()
}

/// A `server.proxy` entry as the built-in proxy reads it per request, built
/// once at boot: a `^` context compiled, a `{from, to}` rewrite compiled with
/// its replacement translated, the entry's `headers` parsed.
#[derive(Debug)]
pub struct ProxyRoute {
    pub context: String,
    pub entry: oj_config::ProxyEntry,
    /// `Some` for a `^` context the engine compiled; `None` for a prefix, and
    /// for a `^` context it could not compile, which never matches here.
    pub(crate) context_regex: Option<regex::Regex>,
    /// The rewrite's `from` compiled and its `to` as the regex crate reads it;
    /// `None` when there is no rewrite, or `from` does not compile (then the
    /// entry's `from` is taken literally).
    pub(crate) rewrite: Option<(regex::Regex, String)>,
    /// The entry's `headers`; a name or value http cannot carry is left out.
    pub(crate) headers: Vec<(header::HeaderName, header::HeaderValue)>,
    /// A launcher's entry (`OJ_SERVER_PROXY`), not the config's: the plugin
    /// host's proxy has no entry for it, so the built-in proxy serves it
    /// whatever the config runs.
    pub(crate) direct: bool,
}

impl ProxyRoute {
    /// A launcher's route (see [`server_proxy_knob`]).
    pub fn direct(context: String, entry: oj_config::ProxyEntry) -> Self {
        Self {
            direct: true,
            ..Self::new(context, entry)
        }
    }

    pub fn new(context: String, entry: oj_config::ProxyEntry) -> Self {
        let context_regex = proxy_context_regex(&context);
        let rewrite = entry.rewrite().and_then(|(from, to)| {
            regex::Regex::new(from)
                .ok()
                .map(|re| (re, js_replacement(to)))
        });
        let headers = entry
            .options()
            .and_then(|o| o.headers.as_ref())
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| {
                        Some((
                            header::HeaderName::from_bytes(name.as_bytes()).ok()?,
                            header::HeaderValue::from_str(value).ok()?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            context,
            entry,
            context_regex,
            rewrite,
            headers,
            direct: false,
        }
    }
}

/// The `server.proxy` entries a launcher hands `oj dev` in `OJ_SERVER_PROXY`
/// (a JSON object of context to target or options, as a config writes them),
/// served ahead of the config's by the built-in proxy; None when unset. Read
/// in Rust at boot, not by the config: an entry a launcher varies per run (a
/// token in its `headers`) costs no config evaluation and misses no cache.
pub fn server_proxy_knob() -> anyhow::Result<Option<oj_config::ProxyMap>> {
    match &oj_env::get().knobs.server_proxy {
        Some(raw) => parse_server_proxy(raw)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("OJ_SERVER_PROXY: {e}")),
        None => Ok(None),
    }
}

/// `OJ_SERVER_PROXY`'s value as a proxy map, in the order written. An entry
/// the built-in proxy could not serve on its own is refused, not left to a
/// plugin host that never sees it: a target that is not a url string, an
/// option only the host applies, a `^` context or a rewrite's `from` oj's
/// regex engine cannot compile.
pub fn parse_server_proxy(raw: &str) -> Result<oj_config::ProxyMap, String> {
    let map: oj_config::ProxyMap = serde_json::from_str(raw)
        .map_err(|e| format!("not a JSON object of server.proxy entries: {e}"))?;
    for (context, entry) in &map {
        if entry.target().is_empty() {
            return Err(format!("entry {context:?}: the target must be a url"));
        }
        if entry.needs_plugin_host() {
            return Err(format!(
                "entry {context:?}: an option only the plugin host applies"
            ));
        }
        if context.starts_with('^') {
            regex::Regex::new(context)
                .map_err(|e| format!("entry {context:?}: the context does not compile: {e}"))?;
        }
        if let Some((from, _)) = entry.rewrite() {
            regex::Regex::new(from).map_err(|e| {
                format!("entry {context:?}: the rewrite's from does not compile: {e}")
            })?;
        }
    }
    Ok(map)
}

/// The url the target gets: the request's path and query, through the
/// entry's `{from, to}` rewrite. `from` is a regex over path plus query and
/// `to` its JS replacement (`$1`, `$&`), as the plugin host applies it,
/// Vite's rewrite seeing `req.url`; a `from` oj's engine cannot compile is
/// taken literally (the host is kept for such an entry).
pub(crate) fn proxy_target(route: &ProxyRoute, path: &str, query: Option<&str>) -> String {
    let mut url = match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    if let Some((from, to)) = route.entry.rewrite() {
        url = match &route.rewrite {
            Some((re, to)) => re.replacen(&url, 1, to.as_str()).into_owned(),
            None => url.replacen(from, to, 1),
        };
    }
    format!("{}{}", route.entry.target().trim_end_matches('/'), url)
}

/// A JS `String.replace` replacement as the regex crate reads it: `$&` is
/// `$0`, and a numbered group is braced so a letter after it is text.
fn js_replacement(to: &str) -> String {
    let mut out = String::with_capacity(to.len() + 4);
    let mut chars = to.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('&') => {
                chars.next();
                out.push_str("${0}");
            }
            Some('$') => {
                chars.next();
                out.push_str("$$");
            }
            Some(d) if d.is_ascii_digit() => {
                let mut digits = String::new();
                while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                    digits.push(*d);
                    chars.next();
                }
                out.push_str(&format!("${{{digits}}}"));
            }
            _ => out.push('$'),
        }
    }
    out
}

/// http-proxy's `headers`: each set on the outgoing request, over a
/// browser header of the same name.
fn set_entry_headers(
    outgoing: &mut HeaderMap,
    headers: &[(header::HeaderName, header::HeaderValue)],
) {
    for (name, value) in headers {
        outgoing.insert(name.clone(), value.clone());
    }
}

pub(crate) async fn proxy_middleware(
    State(state): State<Arc<ServerState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();
    // Vite matches contexts against path plus query, so a `^` regex context
    // can key off a query parameter.
    let url = match req.uri().query() {
        Some(q) => format!("{path}?{q}"),
        None => path.clone(),
    };
    let routes = Arc::clone(&state.proxy);
    let Some(route) = select_proxy(&routes, &url) else {
        // A `^` context oj's regex engine cannot compile never matches here
        // (noted once at startup): the plugin host, kept for it, proxies the
        // request when no route claims it.
        return next.run(req).await;
    };

    // `ws: true` upgrades are tunneled by the Rust proxy; the Node proxy never
    // handles upgrades (a worker's outbound fetch is never one).
    if route.entry.ws() && is_websocket_upgrade(req.headers()) {
        let target = proxy_target(route, &path, req.uri().query());
        return proxy_websocket(state, req, Some(route), &target).await;
    }

    // `ws: false` (Vite default): relay the upgrade to the plugin middleware
    // server's `upgrade` listeners; vite-hmr/vite-ping stay with oj's endpoint.
    if is_websocket_upgrade(req.headers()) && vite_ws_subprotocol(req.headers()).is_none() {
        if let Some(port) = state.plugin_serve.mw_port() {
            return relay_upgrade_to_plugin_middleware(state, req, port).await;
        }
    }

    // With a plugin host running, browser and worker share ONE Vite-shaped proxy
    // there (function rewrite/configure/bypass intact); the ORIGINAL unstripped
    // path is forwarded and re-matched by the Node proxy. Not a launcher's
    // route: the host's config has no entry for it.
    if !route.direct {
        if let Some(port) = state.plugin_serve.mw_port() {
            return delegate_to_node_proxy(next, port, req).await;
        }
    }

    // Fallback (no plugin host, or the boot window before the middleware port
    // is known): the Rust proxy forwards directly with the {from,to} rewrite.
    let target = proxy_target(route, &path, req.uri().query());
    forward_direct(&state, req, route, &target).await
}

/// The Rust-side proxy: forward to `target` and stream the reply back.
async fn forward_direct(
    state: &ServerState,
    req: axum::extract::Request,
    route: &ProxyRoute,
    target: &str,
) -> Response {
    const BUFFER_LIMIT: usize = 1024 * 1024;
    let entry = &route.entry;
    let prefix = route.context.as_str();
    let opts = entry.options();
    let follow = opts.is_some_and(|o| o.follow_redirects == Some(true));
    let method = req.method().clone();
    let mut req_headers = req.headers().clone();
    if opts.is_some_and(|o| o.xfwd == Some(true)) {
        add_forwarded_headers(&mut req_headers, false);
    }
    let client = if entry.secure() {
        &state.http
    } else {
        state
            .http_insecure
            .get_or_init(|| plugin_mw::browser_hop_client(true))
    };
    let mut outgoing = HeaderMap::new();
    for (name, value) in req_headers.iter() {
        outgoing.append(name, value.clone());
    }
    // http-proxy's `headers`: set after the browser's, so an entry's value
    // wins; `changeOrigin` then drops the Host, so the target's wins over both.
    set_entry_headers(&mut outgoing, &route.headers);
    if entry.change_origin() {
        outgoing.remove(header::HOST);
    }
    let host = req_headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let finish = |resp: reqwest::Response| {
        // Stream the upstream body so SSE/long-polling arrive chunk by chunk.
        let mut resp = stream_reqwest_response(resp);
        if let Some(opts) = opts {
            let status = resp.status().as_u16();
            rewrite_reply_headers(opts, host.as_deref(), status, resp.headers_mut());
        }
        resp
    };

    if follow {
        // follow-redirects replays the body on each hop, so it holds the
        // request body, up to its 10 MiB maxBodyLength.
        let body = match axum::body::to_bytes(req.into_body(), FOLLOW_MAX_BODY).await {
            Ok(b) => b,
            Err(e) => return bad_gateway(format!("oj proxy to {prefix} failed: {e}")),
        };
        return match follow_redirects(client, method, target, outgoing, body).await {
            Ok(resp) => finish(resp),
            Err(e) => bad_gateway(format!("oj proxy to {prefix} failed: {e}")),
        };
    }

    // Buffer small bodies to preserve Content-Length; stream chunked or large
    // bodies so uploads are not capped.
    let content_length = req_headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let chunked = req_headers.contains_key(header::TRANSFER_ENCODING);
    let stream_request = chunked || content_length.is_some_and(|n| n > BUFFER_LIMIT as u64);
    let body: reqwest::Body = if stream_request {
        reqwest::Body::wrap_stream(req.into_body().into_data_stream())
    } else {
        match axum::body::to_bytes(req.into_body(), BUFFER_LIMIT).await {
            Ok(b) => reqwest::Body::from(b),
            Err(e) => return bad_gateway(format!("oj proxy: body read: {e}")),
        }
    };
    match client
        .request(method, target)
        .headers(outgoing)
        .body(body)
        .send()
        .await
    {
        Ok(resp) => finish(resp),
        Err(e) => bad_gateway(format!("oj proxy to {prefix} failed: {e}")),
    }
}

/// follow-redirects' limits, which http-proxy uses for `followRedirects`.
const FOLLOW_MAX_REDIRECTS: usize = 21;
const FOLLOW_MAX_BODY: usize = 10 * 1024 * 1024;

/// `followRedirects: true`, with follow-redirects' rules (http-proxy forwards
/// through it): at most 21 hops; a 301/302 answering a POST, or a 303
/// answering anything but GET/HEAD, continues as a body-less GET without its
/// `content-*` headers; every other hop replays the method and the body; the
/// Host header gives way to the next URL's; credentials and cookies are
/// dropped when the next hop leaves the host (or its subdomains) or
/// downgrades from https.
pub(crate) async fn follow_redirects(
    client: &reqwest::Client,
    mut method: Method,
    target: &str,
    mut headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<reqwest::Response, String> {
    let mut url = reqwest::Url::parse(target).map_err(|e| e.to_string())?;
    let mut body = Some(body);
    for _ in 0..=FOLLOW_MAX_REDIRECTS {
        let mut request = client
            .request(method.clone(), url.clone())
            .headers(headers.clone());
        if let Some(b) = &body {
            request = request.body(b.clone());
        }
        let resp = request.send().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let Some(location) = location.filter(|_| (300..400).contains(&status)) else {
            return Ok(resp);
        };
        let next = url.join(&location).map_err(|e| e.to_string())?;
        if ((status == 301 || status == 302) && method == Method::POST)
            || (status == 303 && method != Method::GET && method != Method::HEAD)
        {
            method = Method::GET;
            body = None;
            let content: Vec<_> = headers
                .keys()
                .filter(|k| k.as_str().starts_with("content-"))
                .cloned()
                .collect();
            for k in content {
                headers.remove(k);
            }
        }
        let current_host = headers
            .remove(header::HOST)
            .and_then(|v| v.to_str().ok().map(str::to_string))
            .unwrap_or_else(|| url_host(&url));
        let next_host = url_host(&next);
        let subdomain = next_host.ends_with(&format!(".{current_host}"));
        if (next.scheme() != url.scheme() && next.scheme() != "https")
            || (next_host != current_host && !subdomain)
        {
            for k in [
                header::AUTHORIZATION,
                header::PROXY_AUTHORIZATION,
                header::COOKIE,
            ] {
                headers.remove(k);
            }
        }
        url = next;
    }
    Err("Maximum number of redirects exceeded".to_string())
}

/// http-proxy-3's XHeaders (passes/web-incoming.js, ws-incoming.js) for
/// `xfwd: true`: the browser's address, the Host's port (else the scheme's),
/// and the protocol, each appended to any value already there; on a plain
/// request also `x-forwarded-host`, when none came in.
pub(crate) fn add_forwarded_headers(headers: &mut HeaderMap, websocket: bool) {
    let conn = crate::tls::client_conn();
    let encrypted = conn.is_some_and(|c| c.encrypted);
    // The Host as text (empty when it is none), the value itself kept for
    // `x-forwarded-host` below.
    let host = headers
        .get(header::HOST)
        .filter(|v| v.to_str().is_ok())
        .cloned()
        .unwrap_or_else(|| header::HeaderValue::from_static(""));
    // common.getPort: the first `:<digits>` of the Host.
    static PORT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let port = PORT
        .get_or_init(|| regex::Regex::new(r":(\d+)").expect("port regex"))
        .captures(host.to_str().unwrap_or(""))
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| if encrypted { "443" } else { "80" }.to_string());
    let proto = match (websocket, encrypted) {
        (false, false) => "http",
        (false, true) => "https",
        (true, false) => "ws",
        (true, true) => "wss",
    };
    let values = [
        ("x-forwarded-for", conn.map(|c| c.addr.ip().to_string())),
        ("x-forwarded-port", Some(port)),
        ("x-forwarded-proto", Some(proto.to_string())),
    ];
    for (name, value) in values {
        let Some(value) = value else { continue };
        // Node joins repeated headers with ", " before http-proxy appends.
        let existing: Vec<&str> = headers
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let joined = if existing.is_empty() {
            value
        } else {
            format!("{},{value}", existing.join(", "))
        };
        if let Ok(v) = header::HeaderValue::from_str(&joined) {
            headers.insert(name, v);
        }
    }
    if !websocket && !headers.contains_key("x-forwarded-host") {
        headers.insert("x-forwarded-host", host);
    }
}

/// http-proxy-3's web-outgoing passes on a reply (setRedirectHostRewrite and
/// writeHeaders' cookie rewrites), applied only when the entry asks: a
/// redirect's `Location` on the target's host moves to `hostRewrite`, or the
/// browser's Host with `autoRewrite`, and `protocolRewrite` swaps its scheme;
/// every `Set-Cookie` gets its `domain` / `path` rewritten.
pub(crate) fn rewrite_reply_headers(
    opts: &oj_config::ProxyOptions,
    request_host: Option<&str>,
    status: u16,
    headers: &mut HeaderMap,
) {
    let rewrites_location = opts.host_rewrite.is_some()
        || opts.auto_rewrite == Some(true)
        || opts.protocol_rewrite.is_some();
    // http-proxy's redirectRegex, /^201|30(1|2|7|8)$/.
    let redirect = matches!(status, 201 | 301 | 302 | 307 | 308);
    if rewrites_location && redirect {
        if let Some(location) = headers.get(header::LOCATION).and_then(|v| v.to_str().ok()) {
            let target = proxy_url(&opts.target);
            let mut u = proxy_url(location);
            if url_host(&target) == url_host(&u) {
                if let Some(host) = &opts.host_rewrite {
                    set_url_host(&mut u, host);
                } else if opts.auto_rewrite == Some(true) {
                    set_url_host(&mut u, request_host.unwrap_or(""));
                }
                if let Some(protocol) = &opts.protocol_rewrite {
                    let _ = u.set_scheme(protocol.trim_end_matches(':'));
                }
                if let Ok(v) = header::HeaderValue::from_str(u.as_str()) {
                    headers.insert(header::LOCATION, v);
                }
            }
        }
    }
    let domain = opts.cookie_domain_rewrite.as_ref().and_then(|c| c.config());
    let path = opts.cookie_path_rewrite.as_ref().and_then(|c| c.config());
    if domain.is_none() && path.is_none() {
        return;
    }
    let cookies: Vec<String> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    if cookies.is_empty() {
        return;
    }
    headers.remove(header::SET_COOKIE);
    for mut cookie in cookies {
        if let Some(config) = &domain {
            cookie = rewrite_cookie_property(&cookie, config, "domain");
        }
        if let Some(config) = &path {
            cookie = rewrite_cookie_property(&cookie, config, "path");
        }
        if let Ok(v) = header::HeaderValue::from_str(&cookie) {
            headers.append(header::SET_COOKIE, v);
        }
    }
}

/// http-proxy-3's common.toURL: relative to `http://base.invalid`, a
/// protocol-relative url kept under that base.
fn proxy_url(url: &str) -> reqwest::Url {
    let base = reqwest::Url::parse("http://base.invalid").expect("base url");
    let url = if url.starts_with("//") {
        format!("http://base.invalid{url}")
    } else {
        url.to_string()
    };
    base.join(&url).unwrap_or(base)
}

/// A URL's `host` as the WHATWG URL reports it: the port only when it is not
/// the scheme's default.
fn url_host(u: &reqwest::Url) -> String {
    match (u.host_str(), u.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => String::new(),
    }
}

/// The WHATWG `url.host = value` setter: the host, and the port when given.
fn set_url_host(u: &mut reqwest::Url, value: &str) {
    let Ok(parsed) = reqwest::Url::parse(&format!("http://{value}")) else {
        return;
    };
    let Some(host) = parsed.host_str() else {
        return;
    };
    if u.set_host(Some(host)).is_err() {
        return;
    }
    let explicit = value
        .rsplit_once(':')
        .filter(|(h, p)| !h.is_empty() && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|(_, p)| p.parse::<u16>().ok());
    if let Some(port) = explicit {
        let _ = u.set_port(Some(port));
    }
}

/// http-proxy-3's rewriteCookieProperty: the first `; <property>=<value>`
/// becomes the configured value for `<value>` (or for `"*"`), and is removed
/// when that is empty; an unlisted value stays.
fn rewrite_cookie_property(
    cookie: &str,
    config: &std::collections::BTreeMap<String, String>,
    property: &str,
) -> String {
    // The two properties http-proxy rewrites, each compiled once.
    static DOMAIN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| cookie_property_regex("domain"));
    static PATH: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| cookie_property_regex("path"));
    let re = match property {
        "domain" => &*DOMAIN,
        "path" => &*PATH,
        other => unreachable!("no cookie rewrite for {other}"),
    };
    let Some(caps) = re.captures(cookie) else {
        return cookie.to_string();
    };
    let previous = &caps[2];
    let Some(next) = config.get(previous).or_else(|| config.get("*")) else {
        return cookie.to_string();
    };
    let whole = caps.get(0).expect("match");
    let replacement = if next.is_empty() {
        String::new()
    } else {
        format!("{}{next}", &caps[1])
    };
    format!(
        "{}{replacement}{}",
        &cookie[..whole.start()],
        &cookie[whole.end()..]
    )
}

fn cookie_property_regex(property: &str) -> regex::Regex {
    regex::Regex::new(&format!(r"(?i)(;\s*{property}=)([^;]+)")).expect("cookie regex")
}

/// Compiled `^` proxy context (Vite: `new RegExp(context)`); `None` for prefixes.
/// An uncompilable pattern is noted once and then never matches here: the
/// plugin host, which the dev server keeps for it, runs it as JS does.
pub(crate) fn proxy_context_regex(context: &str) -> Option<regex::Regex> {
    if !context.starts_with('^') {
        return None;
    }
    match regex::Regex::new(context) {
        Ok(re) => Some(re),
        Err(err) => {
            eprintln!(
                "oj: server.proxy context {context:?} is a regex oj's engine cannot compile \
                 ({err}), a JS lookahead or backreference, say: the plugin host runs it."
            );
            None
        }
    }
}

/// Vite's `doesProxyContextMatchUrl`: a `^` context is a regex tested against
/// the request url (path plus query), any other context is a path prefix.
pub fn proxy_context_matches(context: &str, url: &str) -> bool {
    if let Some(re) = proxy_context_regex(context) {
        return re.is_match(url);
    }
    url.starts_with(context)
}

/// The route for a url: the first matching context in the order the config
/// writes them, as Vite's proxy middleware takes it (a `^` context that did
/// not compile never matches).
pub(crate) fn select_proxy<'a>(routes: &'a [ProxyRoute], url: &str) -> Option<&'a ProxyRoute> {
    routes.iter().find(|route| match &route.context_regex {
        Some(re) => re.is_match(url),
        None => !route.context.starts_with('^') && url.starts_with(route.context.as_str()),
    })
}

pub fn is_websocket_upgrade(h: &HeaderMap) -> bool {
    h.get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

/// The http(s) origin of a ws(s) target url, for `rewriteWsOrigin`.
pub(crate) fn ws_target_origin(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (s, r),
        None => return url.to_string(),
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let scheme = match scheme {
        "wss" => "https",
        "ws" => "http",
        other => other,
    };
    format!("{scheme}://{authority}")
}

pub(crate) fn ws_target_url(target: &str) -> String {
    if let Some(rest) = target.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = target.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        target.to_string()
    }
}

/// Request headers that travel to the upstream WebSocket. The handshake headers
/// are regenerated by the client library (duplicates would fail its handshake).
pub(crate) fn ws_forwardable_header(name: &header::HeaderName) -> bool {
    !matches!(
        *name,
        header::HOST
            | header::CONNECTION
            | header::UPGRADE
            | header::SEC_WEBSOCKET_KEY
            | header::SEC_WEBSOCKET_VERSION
            | header::SEC_WEBSOCKET_ACCEPT
            | header::SEC_WEBSOCKET_EXTENSIONS
            | header::CONTENT_LENGTH
            | header::TRANSFER_ENCODING
    )
}

impl ServerState {
    /// rustls config for a proxied `wss://` target, built once: platform trust
    /// store, or no certificate check when the entry says `secure: false`.
    fn proxy_tls_config(
        &self,
        secure: bool,
    ) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
        self.proxy_tls[usize::from(!secure)]
            .get_or_init(|| proxy_tls_config(secure).map(std::sync::Arc::new))
            .clone()
    }
}

pub(crate) fn proxy_tls_config(secure: bool) -> Result<rustls::ClientConfig, String> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(std::sync::Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    if secure {
        return Ok(builder
            .with_platform_verifier()
            .map_err(|e| e.to_string())?
            .with_no_client_auth());
    }
    Ok(builder
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAnyCertificate(provider)))
        .with_no_client_auth())
}

/// `secure: false`: the certificate is not checked; signatures still are, so the
/// connection is at least the one the server we reached is speaking on.
#[derive(Debug)]
pub(crate) struct AcceptAnyCertificate(std::sync::Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Hand an unclaimed browser upgrade to the plugin middleware server so
/// configureServer `upgrade` listeners fire (Vite shared-httpServer parity).
pub(crate) async fn relay_upgrade_to_plugin_middleware(
    state: Arc<ServerState>,
    req: axum::extract::Request,
    port: u16,
) -> Response {
    let raw = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string());
    let target = format!("http://127.0.0.1:{port}{raw}");
    proxy_websocket(state, req, None, &target).await
}

/// `ws: true`: accept the browser's WebSocket, open one to the target with the
/// same path/query/subprotocols/cookies, relay both ways (Vite: http-proxy `ws`).
pub(crate) async fn proxy_websocket(
    state: Arc<ServerState>,
    req: axum::extract::Request,
    route: Option<&ProxyRoute>,
    target: &str,
) -> Response {
    let (mut parts, _body) = req.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(u) => u,
        Err(rejection) => return rejection.into_response(),
    };
    let url = ws_target_url(target);
    let upstream_req = match upstream_ws_request(&url, &parts.headers, route) {
        Ok(r) => r,
        Err(msg) => return bad_gateway(msg),
    };
    // `wss://`: tungstenite dials TCP and TLS itself with the rustls config
    // (`secure: false` accepts any certificate), as http-proxy does.
    let connector = if url.starts_with("wss://") {
        match state.proxy_tls_config(route.is_none_or(|r| r.entry.secure())) {
            Ok(cfg) => Some(tokio_tungstenite::Connector::Rustls(cfg)),
            Err(e) => return bad_gateway(format!("oj proxy: tls config: {e}")),
        }
    } else {
        Some(tokio_tungstenite::Connector::Plain)
    };
    // No oj-side deadline, matching Vite: an unclaimed upgrade dangles until
    // the client gives up; hyper aborts this future on client disconnect.
    let connected =
        tokio_tungstenite::connect_async_tls_with_config(upstream_req, None, false, connector)
            .await;
    let (upstream, upstream_resp) = match connected {
        Ok(pair) => pair,
        Err(e) => return bad_gateway(format!("oj proxy: websocket to {url} failed: {e}")),
    };
    let selected = upstream_resp
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let upgrade = match selected {
        Some(p) => upgrade.protocols([p]),
        None => upgrade,
    };
    upgrade.on_upgrade(move |client| relay_ws(client, upstream))
}

/// The upstream handshake request (Err: the 502 message). tungstenite takes a
/// ready-made request as-is: handshake headers must be set explicitly (it
/// generates them only for a bare url).
fn upstream_ws_request(
    url: &str,
    headers: &HeaderMap,
    route: Option<&ProxyRoute>,
) -> Result<axum::http::Request<()>, String> {
    let entry = route.map(|r| &r.entry);
    let target_uri: Uri = url
        .parse()
        .map_err(|e| format!("oj proxy: bad websocket target {url}: {e}"))?;
    // host:port without userinfo, the same authority the dial uses.
    let target_host = match (target_uri.host(), target_uri.port_u16()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => String::new(),
    };
    // http-proxy keeps the browser's Host unless `changeOrigin` asks for the
    // target's; `rewriteWsOrigin` (Vite) swaps the Origin for the target's origin.
    let change_origin = entry.is_some_and(|e| e.change_origin());
    let host = if change_origin {
        target_host
    } else {
        headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .unwrap_or(target_host)
    };
    let mut builder = axum::http::Request::builder()
        .uri(url)
        .header(header::HOST, host.as_str())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(
            header::SEC_WEBSOCKET_KEY,
            ts::handshake::client::generate_key(),
        );
    let rewrite_origin = entry.is_some_and(|e| e.rewrite_ws_origin());
    let mut forwarded = headers.clone();
    if entry
        .and_then(|e| e.options())
        .is_some_and(|o| o.xfwd == Some(true))
    {
        add_forwarded_headers(&mut forwarded, true);
    }
    for (name, value) in forwarded.iter() {
        if !ws_forwardable_header(name) {
            continue;
        }
        if *name == header::ORIGIN && rewrite_origin {
            builder = builder.header(name, ws_target_origin(url));
            continue;
        }
        builder = builder.header(name, value);
    }
    let mut req = builder
        .body(())
        .map_err(|e| format!("oj proxy: ws request: {e}"))?;
    // http-proxy sets an entry's `headers` on the upgrade too, then
    // `changeOrigin` the target's Host and `rewriteWsOrigin` (Vite, in
    // proxyReqWs) the target's Origin over them.
    if let Some(route) = route.filter(|r| !r.headers.is_empty()) {
        set_entry_headers(req.headers_mut(), &route.headers);
        if change_origin {
            if let Ok(value) = header::HeaderValue::from_str(&host) {
                req.headers_mut().insert(header::HOST, value);
            }
        }
        if rewrite_origin && req.headers().contains_key(header::ORIGIN) {
            if let Ok(value) = header::HeaderValue::from_str(&ws_target_origin(url)) {
                req.headers_mut().insert(header::ORIGIN, value);
            }
        }
    }
    Ok(req)
}

/// Pump messages both ways until either side ends, then close the other.
async fn relay_ws(
    client: axum::extract::ws::WebSocket,
    upstream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let (mut up_tx, mut up_rx) = upstream.split();
    let (mut cl_tx, mut cl_rx) = client.split();
    let client_to_upstream = async {
        while let Some(Ok(m)) = cl_rx.next().await {
            if up_tx.send(to_ts(m)).await.is_err() {
                break;
            }
        }
        let _ = up_tx.close().await;
    };
    let upstream_to_client = async {
        while let Some(Ok(m)) = up_rx.next().await {
            if let Some(m) = from_ts(m) {
                if cl_tx.send(m).await.is_err() {
                    break;
                }
            }
        }
        let _ = cl_tx.close().await;
    };
    tokio::join!(client_to_upstream, upstream_to_client);
}

fn to_ts(m: Message) -> ts::Message {
    match m {
        Message::Text(t) => ts::Message::Text(ts::Utf8Bytes::from(t.as_str())),
        Message::Binary(b) => ts::Message::Binary(b),
        Message::Ping(b) => ts::Message::Ping(b),
        Message::Pong(b) => ts::Message::Pong(b),
        Message::Close(c) => ts::Message::Close(c.map(|c| ts::protocol::CloseFrame {
            code: ts::protocol::frame::coding::CloseCode::from(c.code),
            reason: ts::Utf8Bytes::from(c.reason.as_str()),
        })),
    }
}

fn from_ts(m: ts::Message) -> Option<Message> {
    Some(match m {
        ts::Message::Text(t) => Message::Text(t.as_str().into()),
        ts::Message::Binary(b) => Message::Binary(b),
        ts::Message::Ping(b) => Message::Ping(b),
        ts::Message::Pong(b) => Message::Pong(b),
        ts::Message::Close(c) => Message::Close(c.map(|c| axum::extract::ws::CloseFrame {
            code: c.code.into(),
            reason: c.reason.as_str().into(),
        })),
        ts::Message::Frame(_) => return None,
    })
}
