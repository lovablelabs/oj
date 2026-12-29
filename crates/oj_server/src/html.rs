use super::*;

/// `url` is the request path (ctx.path), `file` the html on disk (ctx.filename),
/// `original_url` the url the browser asked for (ctx.originalUrl: the route a
/// SPA fallback served index.html for). Vite's dev HTML transform runs in the
/// plugin host when a plugin hooks `transformIndexHtml` (its hooks interleave
/// with Vite's), handed the env map and nonce oj already derives; otherwise
/// natively (dev_html). A failing transform fails the request (Vite parity),
/// the page is not served raw.
pub(crate) async fn serve_html(
    state: &Arc<ServerState>,
    bytes: Vec<u8>,
    url: &str,
    original_url: &str,
    file: &Path,
    headers: &HeaderMap,
) -> Response {
    let raw = String::from_utf8_lossy(&bytes).into_owned();
    let html_env = state.html_env_now();
    let transformed = match state
        .plugins
        .as_ref()
        .filter(|_| state.plugins_have_transform_index_html)
    {
        Some(host) => {
            let ctx = serde_json::json!({
                "path": url,
                "filename": file.display().to_string(),
                "originalUrl": original_url,
                "ojHtmlEnv": *html_env,
                "ojCspNonce": state.csp_nonce,
            })
            .to_string();
            host.transform_index_html(&raw, &ctx).await
        }
        // The host's transform runs the StyleX plugin's hook itself; here its
        // tags follow the page's own transform (an ordinary, unordered hook).
        None => native_dev_html(state, &html_env, &raw, url, original_url, file)
            .await
            .map(|out| {
                let base = state.base.as_deref().unwrap_or("/");
                dev_html::inject_head_tags(out, &crate::stylex::html_tags(state, base))
            }),
    };
    match transformed {
        Ok(out) => {
            let out = inject_module_preloads(out, state, file, is_webkit(headers));
            ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], out).into_response()
        }
        Err(e) => {
            eprintln!("oj: transformIndexHtml failed for {url}: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                format!("oj: transformIndexHtml failed for {url}\n{e}"),
            )
                .into_response()
        }
    }
}

/// Vite's dev HTML transform with no plugin hook in it, natively: inline
/// styles compile through oj's CSS pipeline, inline modules wait in the
/// server's html-proxy cache.
async fn native_dev_html(
    state: &Arc<ServerState>,
    html_env: &std::collections::BTreeMap<String, String>,
    raw: &str,
    url: &str,
    original_url: &str,
    file: &Path,
) -> Result<String, String> {
    let base = state.base.as_deref().unwrap_or("/");
    let client_srcs = dev_html::client_srcs(base, &["/@oj/refresh-preamble.js", "/@oj/client.js"]);
    let cfg = dev_html::DevHtmlConfig {
        root: &state.root,
        base,
        env: html_env,
        env_prefixes: &state.env_prefixes,
        nonce: state.csp_nonce.as_deref(),
        client_srcs: &client_srcs,
    };
    let req = dev_html::DevHtmlRequest {
        path: url,
        filename: file,
        original_url,
    };
    dev_html::transform_dev_html(raw, &cfg, &req, &NativeHtml(state)).await
}

struct NativeHtml<'a>(&'a Arc<ServerState>);

impl dev_html::DevHtmlHost for NativeHtml<'_> {
    async fn compile_style(&self, id: &str, code: &str) -> Result<String, String> {
        css_serve::compile_html_style(self.0, id, code.to_string()).await
    }

    fn proxy(&self) -> &dev_html::HtmlProxyCache {
        &self.0.html_proxy
    }
}

/// Vite's `html.cspNonce`: nonce every script/style and stylesheet/modulepreload/
/// preload link without one, plus a `csp-nonce` meta the runtime reads back.
pub fn inject_csp_nonce(html: &str, nonce: &str) -> String {
    let mut out = String::with_capacity(html.len() + 256);
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        let (before, at) = rest.split_at(lt);
        out.push_str(before);
        let name_end = at[1..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .map(|i| i + 1)
            .unwrap_or(at.len());
        let name = at[1..name_end].to_ascii_lowercase();
        let Some(gt) = at.find('>') else {
            out.push_str(at);
            return out;
        };
        let tag = &at[..gt];
        let wants = match name.as_str() {
            "script" | "style" => true,
            "link" => html_tag_attr(tag, "rel").is_some_and(|rel| {
                rel.split_whitespace().any(|r| {
                    matches!(
                        r.to_ascii_lowercase().as_str(),
                        "stylesheet" | "modulepreload" | "preload"
                    )
                })
            }),
            _ => false,
        };
        if wants && html_tag_attr(tag, "nonce").is_none() {
            let body = tag.trim_end_matches('/').trim_end();
            let self_closing = tag.trim_end().ends_with('/');
            out.push_str(body);
            out.push_str(&format!(" nonce=\"{nonce}\""));
            out.push_str(if self_closing { " />" } else { ">" });
        } else {
            out.push_str(&at[..=gt]);
        }
        rest = &at[gt + 1..];
        // Skip raw text content so a `<` inside a script or style body is not
        // read as a tag.
        if matches!(name.as_str(), "script" | "style") && !tag.trim_end().ends_with('/') {
            let close = format!("</{name}");
            if let Some(end) = rest
                .as_bytes()
                .windows(close.len())
                .position(|w| w.eq_ignore_ascii_case(close.as_bytes()))
            {
                out.push_str(&rest[..end]);
                rest = &rest[end..];
            }
        }
    }
    out.push_str(rest);
    if !out.contains("property=\"csp-nonce\"") {
        let meta = format!("<meta property=\"csp-nonce\" nonce=\"{nonce}\">");
        out = insert_after_head(&out, &meta);
    }
    out
}

/// `html` with `tags` on a new line right after `<head>`, else prepended.
pub(crate) fn insert_after_head(html: &str, tags: &str) -> String {
    match html.find("<head>") {
        Some(idx) => {
            let at = idx + "<head>".len();
            format!("{}\n{tags}{}", &html[..at], &html[at..])
        }
        None => format!("{tags}\n{html}"),
    }
}

pub(crate) async fn serve_index_html(
    state: &Arc<ServerState>,
    original_url: &str,
    headers: &HeaderMap,
) -> Response {
    match tokio::fs::read(state.root.join("index.html")).await {
        Ok(bytes) => {
            serve_html(
                state,
                bytes,
                "/index.html",
                original_url,
                &state.root.join("index.html"),
                headers,
            )
            .await
        }
        Err(_) => (StatusCode::NOT_FOUND, "oj: index.html not found").into_response(),
    }
}

/// Vite htmlFallback rewrite target: trailing slash means the directory's
/// `index.html`, else the `.html` sibling; explicit `.html` is left alone.
pub(crate) fn html_fallback_candidate(rel: &str) -> Option<String> {
    if rel.is_empty() || rel.ends_with(".html") {
        return None;
    }
    if rel.ends_with('/') {
        Some(format!("{rel}index.html"))
    } else {
        Some(format!("{rel}.html"))
    }
}

/// Vite's htmlFallback only acts on requests that accept html: no `Accept`, an
/// empty one, or one naming `text/html` or `*/*`.
pub(crate) fn accepts_html_fallback(headers: &HeaderMap) -> bool {
    match headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(a) => a.is_empty() || a.contains("text/html") || a.contains("*/*"),
    }
}

/// A request the browser makes for a script (`Sec-Fetch-Dest: script`).
pub(crate) fn fetches_script(headers: &HeaderMap) -> bool {
    headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok()) == Some("script")
}

pub(crate) fn is_spa_navigation(rel: &str, headers: &HeaderMap) -> bool {
    if rel.starts_with("src/") || rel.starts_with("node_modules/") {
        return false;
    }
    let last = rel.rsplit('/').next().unwrap_or("");
    let no_extension = !last.contains('.');
    let accepts_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));
    no_extension || accepts_html
}

pub(crate) async fn serve_fallback(
    State(state): State<Arc<ServerState>>,
    mut req: axum::extract::Request,
) -> Response {
    // Past the routes, oj's file lookup and plugin middleware see the URL
    // with its base again, as Vite's configureServer middleware does.
    if let Some(unstripped) = req
        .extensions_mut()
        .remove::<crate::middleware::UnstrippedUri>()
    {
        *req.uri_mut() = unstripped.0;
    }
    // A WebSocket upgrade nothing above claimed (oj's own ws endpoints and
    // `ws: true` proxies run earlier): plugin `upgrade` listeners get it.
    if is_websocket_upgrade(req.headers()) && vite_ws_subprotocol(req.headers()).is_none() {
        if let Some(port) = state.plugin_serve.mw_port() {
            return relay_upgrade_to_plugin_middleware(state, req, port).await;
        }
    }
    if req.method() == Method::GET {
        let headers = req.headers().clone();
        let uri = req.uri().clone();
        return serve_path(State(state), headers, uri).await;
    }
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap_or_default()
        .to_vec();
    match forward_to_plugin_middleware(&state, &method, &uri, &headers, body).await {
        Forwarded::Answered(resp) => resp,
        Forwarded::FellThrough { .. } => (StatusCode::NOT_FOUND, "oj: not found").into_response(),
    }
}

/// The preload href: the exact URL the importer names, so preload and import
/// share one cache entry. A url the graph kept with its query (`?raw`,
/// `?inline`, a sheet's `?import`, an asset's `?url`) is that url. A bare
/// path is an import named by its node's path (a script, JSON, a file a
/// plugin makes a module of) or a pre-bundled dependency, which the graph
/// keeps without its version: a pre-bundled entry's current URL from
/// `entries` (file name to URL), whose version moves with every rerun;
/// anything else under `/@oj-deps/` bare, as dep files import their chunks.
/// The sheet and asset rules for a bare path (`?import`; `?url`, or `?import`
/// on an `.svg` a plugin may componentize (`svg_compiled`), for svgr; never
/// the bare url its `<img src>` fetches) are what the graph's own urls say,
/// for a list without them.
pub(crate) fn preload_href(
    root: &Path,
    path: &str,
    entries: &HashMap<String, String>,
    svg_compiled: bool,
) -> String {
    if path.contains('?') {
        path.to_string()
    } else if is_style_url(path) {
        format!("{path}?import")
    } else if !crate::is_dev_server_path(path)
        && !path.contains("/node_modules/")
        && is_asset_path(root, Path::new(path))
    {
        if svg_compiled && path.ends_with(".svg") {
            format!("{path}?import")
        } else {
            format!("{path}?url")
        }
    } else if let Some(url) = path
        .strip_prefix("/@oj-deps/")
        .and_then(|file| entries.get(file))
    {
        url.clone()
    } else {
        path.to_string()
    }
}

/// What a page loads before it runs, which the browser can fetch at once
/// instead of one import level at a time: the static imports reachable from
/// its module scripts, in breadth-first order (the graph records static
/// imports only). Never what only an `import()` reaches (a lazy route loads
/// when it is used, even once the graph knows it), another page's modules,
/// the page's own inline style (its compile is no module the page imports),
/// the files a stylesheet inlined, or oj's own runtime. An import named with
/// a query is listed under that url (`/src/a.md?raw`): the bare path is
/// another module, or none (a Markdown or CSV file is no script).
///
/// Vite's dev page carries no modulepreload: it walks the same imports one
/// round trip per level. Over HTTP/2 with latency that waterfall costs a page
/// its import depth in round trips, which a preview pays on every cold load.
pub(crate) fn static_preloads(
    graph: &oj_graph::ModuleGraph,
    watch_edges: &crate::WatchEdges,
    entries: &[String],
) -> Vec<String> {
    let skip = |url: &str| url.starts_with("/@oj/") || url.contains("html-proxy");
    let mut seen: std::collections::HashSet<String> = entries.iter().cloned().collect();
    let mut listed = seen.clone();
    let mut queue: std::collections::VecDeque<String> = entries.iter().cloned().collect();
    let mut out = Vec::new();
    while let Some(url) = queue.pop_front() {
        // A sheet's imports are the files it inlined: edges for HMR alone.
        if is_style_url(&url) {
            continue;
        }
        let Some(node) = graph.node(Path::new(&url)) else {
            continue;
        };
        let mut imports: Vec<String> = node
            .imports
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        imports.sort();
        let mut named: HashMap<&Path, Vec<&String>> = HashMap::new();
        for (path, url) in &node.import_urls {
            named.entry(path).or_default().push(url);
        }
        for import in imports {
            // A file the module's plugins watched is an edge for HMR alone.
            if skip(&import) || watch_edges.contains(Path::new(&url), Path::new(&import)) {
                continue;
            }
            let urls = match named.get(Path::new(&import)) {
                Some(urls) => urls.clone(),
                None => vec![&import],
            };
            for url in urls {
                if listed.insert(url.clone()) {
                    out.push(url.clone());
                }
            }
            if seen.insert(import.clone()) {
                queue.push_back(import);
            }
        }
    }
    out
}

/// The page's module scripts as the graph names them: `src` without the
/// base or a query oj adds (`?t=`), the page's own inline ones as served.
pub(crate) fn page_module_entries(html: &str, base: &str) -> Vec<String> {
    let mut entries = Vec::new();
    for (at, _) in html.match_indices("<script") {
        let Some(end) = html[at..].find('>') else {
            continue;
        };
        let tag = &html[at..at + end];
        if !html_tag_attr(tag, "type").is_some_and(|t| t.eq_ignore_ascii_case("module")) {
            continue;
        }
        let Some(src) = html_tag_attr(tag, "src").and_then(html_entry_src) else {
            continue;
        };
        let src = match base.strip_suffix('/') {
            Some(prefix) if !prefix.is_empty() => {
                src.strip_prefix(prefix).unwrap_or(&src).to_string()
            }
            _ => src,
        };
        let src = if src.contains("html-proxy") {
            src
        } else {
            src.split('?').next().unwrap_or(&src).to_string()
        };
        if !src.starts_with("/@oj/") {
            entries.push(src);
        }
    }
    entries
}

/// One preload tag. The href is an import's url, query included (`?a&b`, or
/// whatever a plugin's `resolveId` answered), so it is escaped as any
/// attribute value: the browser decodes it back to the url the import asks
/// for.
pub(crate) fn preload_link(href: &str, nonce: &str) -> String {
    format!(
        "<link rel=\"modulepreload\" href=\"{}\"{nonce} />\n",
        crate::dev_html::escape_html(href)
    )
}

/// The page's preloads, before its `</head>`: its static graph once the crawl
/// has walked it, else, for the app's own `index.html`, what the last
/// session's crawl found for it. A `cspNonce` page's links carry the nonce,
/// as its own do.
///
/// WebKit answers a preloaded module from its memory cache without asking the
/// server, whatever the copy's `Cache-Control` says (`no-store` too), for as
/// long as pages keep preloading it. After an edit or a restart it ran the old
/// module, which imported pre-bundled deps under a `?v=` the server no longer
/// has (a 504 on each, and a blank page). So a `webkit` page preloads only urls
/// whose content never changes, and finds the rest as under Vite.
pub(crate) fn inject_module_preloads(
    html: String,
    state: &ServerState,
    file: &Path,
    webkit: bool,
) -> String {
    let base = state.base.as_deref().unwrap_or("/");
    let paths = if *state.crawl_done.borrow() {
        let entries = page_module_entries(&html, base);
        static_preloads(
            &state.graph.lock().unwrap(),
            &state.watch_edges.lock().unwrap(),
            &entries,
        )
    } else if file == state.root.join("index.html") {
        state.preload_snapshot.clone()
    } else {
        Vec::new()
    };
    if paths.is_empty() {
        return html;
    }
    let entries = state.optimized.entry_urls();
    let nonce = state
        .csp_nonce
        .as_deref()
        .map(|n| format!(" nonce=\"{n}\""))
        .unwrap_or_default();
    let links: String = paths
        .iter()
        .map(|p| {
            preload_href(
                &state.root,
                p,
                &entries,
                state.svg_url_may_be_componentized(p),
            )
        })
        .filter(|href| !webkit || is_versioned_dep_url(href))
        .map(|href| preload_link(&href, &nonce))
        .collect();
    match html.find("</head>") {
        Some(idx) => format!("{}{links}{}", &html[..idx], &html[idx..]),
        None => format!("{html}\n{links}"),
    }
}

/// A pre-bundled dep under its version, served `immutable`. A bare dep chunk is
/// not one: the entry urls in it move with each session.
fn is_versioned_dep_url(href: &str) -> bool {
    href.split_once('?').is_some_and(|(path, query)| {
        path.starts_with("/@oj-deps/") && crate::deps::has_version_query(Some(query))
    })
}

/// Whether the browser runs on WebKit: Safari, and every browser on iOS.
/// Chromium's user agent says `AppleWebKit` too, next to `Chrome/`.
fn is_webkit(headers: &HeaderMap) -> bool {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ua| ua.contains("AppleWebKit/") && !ua.contains("Chrome/"))
}

pub fn html_entry_src(src: &str) -> Option<String> {
    let s = src.trim();
    if s.is_empty()
        || s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("//")
        || s.starts_with("data:")
    {
        return None;
    }
    let s = s.strip_prefix("./").unwrap_or(s);
    Some(if s.starts_with('/') {
        s.to_string()
    } else {
        format!("/{s}")
    })
}

pub(crate) fn html_entries(root: &Path) -> Vec<String> {
    let Ok(html) = std::fs::read_to_string(root.join("index.html")) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for tag_start in html.match_indices("<script").map(|(i, _)| i) {
        let Some(tag_end) = html[tag_start..].find('>') else {
            continue;
        };
        let tag = &html[tag_start..tag_start + tag_end];
        if !html_tag_attr(tag, "type").is_some_and(|t| t.eq_ignore_ascii_case("module")) {
            continue;
        }
        if let Some(entry) = html_tag_attr(tag, "src").and_then(html_entry_src) {
            entries.push(entry);
        }
    }
    entries
}

/// Value of attribute `name` in an opening tag: double/single/unquoted, spaces
/// around `=`, case-insensitive whole-word names (`data-src` is not `src`).
pub fn html_tag_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let skip_ws = |mut i: usize| {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut i = tag.find(char::is_whitespace)?;
    while i < len {
        i = skip_ws(i);
        let start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'=' | b'/') {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let attr = &tag[start..i];
        i = skip_ws(i);
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i = skip_ws(i + 1);
        if i >= len {
            return None;
        }
        let (vs, ve) = if matches!(bytes[i], b'"' | b'\'') {
            let q = bytes[i];
            let s = i + 1;
            i = s;
            while i < len && bytes[i] != q {
                i += 1;
            }
            let e = i;
            i += usize::from(i < len);
            (s, e)
        } else {
            let s = i;
            while i < len && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            (s, i)
        };
        if attr.eq_ignore_ascii_case(name) {
            return Some(&tag[vs..ve]);
        }
    }
    None
}
