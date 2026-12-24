use super::*;
use axum::http::HeaderValue;
use std::borrow::Cow;

pub(crate) async fn serve_path(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let path = state
        .base
        .as_deref()
        .and_then(|b| strip_base(uri.path(), b))
        .unwrap_or_else(|| uri.path());
    let decoded = urldecode(path.trim_start_matches('/'));
    let rel = if decoded.is_empty() {
        "index.html"
    } else {
        &decoded
    };

    let internal = match (path.len() != uri.path().len(), uri.query()) {
        (false, _) => None,
        (true, Some(q)) => format!("{path}?{q}").parse::<Uri>().ok(),
        (true, None) => path.parse::<Uri>().ok(),
    };
    if let Some(resp) =
        serve_internal_route(&state, &headers, internal.as_ref().unwrap_or(&uri)).await
    {
        return resp;
    }
    // Internal routes and explicit /@fs URLs have their own policies. An
    // ordinary URL must remain relative after decoding, before any join or
    // fallback (including a plugin middleware rewrite).
    if crate::fs_url_path(path).is_none() && !is_relative_url_path(rel) {
        return (StatusCode::FORBIDDEN, "oj: path traversal denied").into_response();
    }
    // A pre-bundle requested by its own path (`/@fs/…` or under the root) is
    // the bundle's URL, which waits for the bundle like any dep request.
    let named = match rel.strip_prefix("@fs") {
        Some(abs) if abs.starts_with('/') => PathBuf::from(abs),
        _ => state.root.join(rel),
    };
    if let Some(url) = optimized_url_of(&state, &named.to_string_lossy()) {
        return Redirect::temporary(&url).into_response();
    }
    let file = match request_file(&state, &headers, &uri, rel).await {
        Ok(file) => file,
        Err(resp) => return *resp,
    };
    if path_is_denied(&file, &state.root, &state.fs_deny) {
        return (StatusCode::FORBIDDEN, "oj: path denied by server.fs.deny").into_response();
    }
    serve_file(&state, &headers, &uri, &file, rel).await
}

/// oj's own `/@...` routes (optimized deps, stubs, package bundles, virtual
/// modules, plugin resolve/id); `None` for an ordinary file path.
async fn serve_internal_route(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Option<Response> {
    // `base` is already stripped (base_middleware); the StyleX runtime's
    // unprefixed fetch of its sheet passes through it as is.
    let path = uri.path();
    if let Some(resp) = crate::stylex::serve_route(state, path).await {
        return Some(resp);
    }
    if path.starts_with(state.vite_deps_prefix.as_str()) {
        return Some(serve_vite_dep_url(state, headers, path).await);
    }
    // A page navigation to one of Vite's urls (`/@id/x`) is the app's: Vite's
    // transform middleware never answers one.
    if !crate::is_dev_server_request(path, headers) {
        return None;
    }
    if let Some(name) = path.strip_prefix("/@oj-deps/") {
        if name.contains('/') || name.contains("..") {
            return Some((StatusCode::FORBIDDEN, "oj: bad optimized dep path").into_response());
        }
        state.optimized.ready().await;
        // A pending (registered, not yet bundled) dep's request waits for the
        // re-optimization to commit; a `?v=` the committed entry no longer
        // carries is Vite's outdated-request 504 (the page is mid-reload).
        let req_version = uri
            .query()
            .and_then(|q| q.split('&').find_map(|p| p.strip_prefix("v=")));
        if let optimize::DepServe::Outdated = state.optimized.await_dep(name, req_version).await {
            return Some(
                (
                    StatusCode::GATEWAY_TIMEOUT,
                    format!("oj: outdated optimized dep {name}"),
                )
                    .into_response(),
            );
        }
        return Some(
            match tokio::fs::read(state.optimized.dir().join(name)).await {
                Ok(bytes) => dep_response(
                    headers,
                    has_version_query(uri.query()),
                    state.optimized.link_entries(name, bytes),
                ),
                // Vite's optimizedDeps load: a versioned file that is gone
                // (a rerun or another session replaced the bundle) is an
                // outdated request the page reloads past; only an unversioned
                // miss is a dep the optimizer never wrote.
                Err(_) if req_version.is_some() => (
                    StatusCode::GATEWAY_TIMEOUT,
                    format!("oj: outdated optimized dep {name}"),
                )
                    .into_response(),
                Err(_) => (
                    StatusCode::NOT_FOUND,
                    format!("oj: no optimized dep {name}"),
                )
                    .into_response(),
            },
        );
    }
    if let Some(hex) = path.strip_prefix(OPTIONAL_PEER_PREFIX) {
        return Some(match optional_peer_dep_stub(hex) {
            Some(code) => js_response(code),
            None => (StatusCode::NOT_FOUND, "oj: bad optional peer id").into_response(),
        });
    }
    if path == "/@oj-empty" {
        return Some(js_response(
            "// oj: browser-externalized module (package maps it to false)\nexport default {};\nexport const __cjs_exports = {};\n",
        ));
    }
    if let Some(id) = path.strip_prefix("/@virtual/") {
        return Some(match state.virtual_modules.get(id) {
            Some(code) => js_response(code.clone()),
            None => (StatusCode::NOT_FOUND, format!("oj: no virtual module {id}")).into_response(),
        });
    }
    if let Some(hex) = path.strip_prefix("/@presolve/") {
        let id = hex_decode(hex).unwrap_or_default();
        return Some(serve_plugin_resolve(state, &id).await);
    }
    if let Some(seg) = path.strip_prefix("/@id/") {
        // `/@id/<id>` names the whole id, query included (Vite's unwrapId of
        // the url): `/@id/__x00__/page?html-proxy&index=0.js`. oj's own
        // `?importer=` is the one query that is not part of the id.
        let mut spec = decode_at_id(seg);
        let id_path = path.to_string();
        let importer = match uri.query() {
            Some(q) => match q.strip_prefix("importer=") {
                Some(importer) => decode_at_id(importer),
                None => {
                    spec = at_id_with_query(&spec, q);
                    String::new()
                }
            },
            None => String::new(),
        };
        if is_html_proxy(&spec) {
            return Some(serve_html_proxy(state, headers, &spec, &id_path).await);
        }
        if let Some(source) = crate::stylex::virtual_module(state, &spec) {
            // Compiled like any module: the runtime reads `import.meta.hot`.
            let file = state.root.join("__oj_stylex_virtual.js");
            return Some(
                serve_compiled_from(
                    state,
                    &file,
                    &id_path,
                    None,
                    headers,
                    Some(source.to_string()),
                )
                .await,
            );
        }
        // An id nothing resolves or loads (oj's 404) goes on to the app, as
        // Vite's transform hands its `ERR_LOAD_URL` on; a module request keeps it.
        let resp = serve_plugin_id(state, &spec, &importer).await;
        if resp.status() == StatusCode::NOT_FOUND && !fetches_script(headers) {
            return None;
        }
        return Some(resp);
    }
    None
}

/// A `/@id/` id with its url query, minus the HMR timestamp and the `import`
/// flag, which Vite's transform middleware strips before resolving.
fn at_id_with_query(spec: &str, query: &str) -> String {
    crate::hmr::joined_without_query_params(spec, query, |kv| {
        crate::hmr::is_hmr_timestamp(kv) || is_import_flag(kv)
    })
}

/// Vite's `isHtmlProxyRE` (`/[?&]html-proxy\b/`) over a url or id.
fn is_html_proxy(id: &str) -> bool {
    id.match_indices("html-proxy").any(|(at, m)| {
        at > 0
            && matches!(id.as_bytes()[at - 1], b'?' | b'&')
            && id[at + m.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
    })
}

/// An inline module the dev HTML transform lifted out of a page: `id` is
/// Vite's html-proxy id (`/index.html?html-proxy&index=0.js`, or
/// `\0/page?...` for a page with no file), `url` the request path. The
/// plugin host resolves and loads it (Vite's html-inline-proxy plugin), then
/// it compiles like any module, as `<page>.js` beside its page so its
/// relative imports resolve from the page's directory.
async fn serve_html_proxy(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    id: &str,
    url: &str,
) -> Response {
    // A page the native transform served keeps its modules here.
    let (id, source) = match state.html_proxy.load(id, &state.root) {
        Some(source) => (id.to_string(), source),
        None => {
            let Some(host) = &state.plugins else {
                return (
                    StatusCode::NOT_FOUND,
                    format!("oj: no matching HTML proxy module found from {id}"),
                )
                    .into_response();
            };
            let id = match host.resolve_id(id, "").await {
                Ok(Some(resolved)) => resolved,
                Ok(None) => id.to_string(),
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
            };
            match host.load(&id).await {
                Ok(Some(source)) => (id, source),
                Ok(None) => {
                    return (StatusCode::NOT_FOUND, format!("oj: no plugin loaded {id}"))
                        .into_response()
                }
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
            }
        }
    };
    let (page, query) = id.split_once('?').unwrap_or((&id, ""));
    let page = page.trim_start_matches('\0').trim_start_matches('/');
    let file = PathBuf::from(format!("{}.js", state.root.join(page).display()));
    serve_compiled_from(state, &file, url, Some(query), headers, Some(source)).await
}

/// The original request url (Vite's `req.originalUrl`): path and query.
fn original_url(uri: &Uri) -> String {
    uri.path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| uri.path().to_string())
}

/// Ordinary file lookup, shared by direct requests, middleware rewrites and
/// HTML fallback. Never let a found file reach dispatch without the canonical
/// filesystem policy (including targets reached through symlinks).
pub(crate) fn locate_served_file(
    state: &ServerState,
    rel: &str,
) -> Result<Option<PathBuf>, Box<Response>> {
    if !is_relative_url_path(rel) {
        return Err(Box::new(
            (StatusCode::FORBIDDEN, "oj: path traversal denied").into_response(),
        ));
    }
    let Some(file) = locate(&state.root, state.public_dir.as_deref(), rel) else {
        return Ok(None);
    };
    if path_is_denied(&file, &state.root, &state.fs_deny) {
        return Err(Box::new(
            (StatusCode::FORBIDDEN, "oj: path denied by server.fs.deny").into_response(),
        ));
    }
    rooted_file_gate(state, &file).map(Some).ok_or_else(|| {
        Box::new((StatusCode::FORBIDDEN, "oj: path not allow-listed").into_response())
    })
}

/// The file a request names: a gated `/@fs` path, or `rel` under the root or
/// publicDir. A miss is answered here (plugin middleware, plugin load, html
/// fallback, 404).
async fn request_file(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    uri: &Uri,
    rel: &str,
) -> Result<PathBuf, Box<Response>> {
    let path = state
        .base
        .as_deref()
        .and_then(|b| strip_base(uri.path(), b))
        .unwrap_or_else(|| uri.path());
    if let Some(abs) = crate::fs_url_path(path) {
        let abs = PathBuf::from(urldecode(abs).into_owned());
        // Only an existing file is refused or served; a miss goes on to the
        // app, as sirv hands it on in Vite's serveRawFsMiddleware.
        if !abs.is_file() {
            return Err(Box::new(serve_missing(state, headers, uri, rel).await));
        }
        let Some(real) = fs_gate(state, &abs) else {
            return Err(Box::new(
                (StatusCode::FORBIDDEN, "oj: /@fs path not allow-listed").into_response(),
            ));
        };
        // Served from outside the root (a linked workspace package):
        // the root watch does not cover it.
        ensure_watched_file(state, &real);
        return Ok(real);
    }
    match locate_served_file(state, rel)? {
        Some(file) => Ok(file),
        None => Err(Box::new(serve_missing(state, headers, uri, rel).await)),
    }
}

async fn serve_missing(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    uri: &Uri,
    rel: &str,
) -> Response {
    match forward_to_plugin_middleware(state, &Method::GET, uri, headers, Vec::new()).await {
        Forwarded::Answered(resp) => return resp,
        // A middleware rewrote `req.url` and passed the request on: Vite's
        // static and HTML middlewares, which run after a plugin's, serve the
        // url it left (an MPA plugin maps `/page` to `/page/index.html` this
        // way), so the rewritten url is served as if asked for, without
        // going through the middleware again.
        Forwarded::FellThrough {
            rewritten: Some(target),
        } => return serve_rewritten(state, headers, &target).await,
        Forwarded::FellThrough { rewritten: None } => {}
    }
    if let Some(resp) = serve_plugin_load_fallback(state, uri).await {
        return resp;
    }
    serve_fallback(state, headers, uri, rel).await
}

/// The url a plugin middleware rewrote a request to: the file it names, or
/// the HTML fallback for it, as Vite's later middlewares would serve it.
async fn serve_rewritten(state: &Arc<ServerState>, headers: &HeaderMap, uri: &Uri) -> Response {
    let path = state
        .base
        .as_deref()
        .and_then(|b| strip_base(uri.path(), b))
        .unwrap_or_else(|| uri.path());
    let decoded = urldecode(path.trim_start_matches('/'));
    let rel = if decoded.is_empty() {
        "index.html"
    } else {
        &decoded
    };
    match locate_served_file(state, rel) {
        Ok(Some(file)) => return serve_file(state, headers, uri, &file, rel).await,
        Err(resp) => return *resp,
        Ok(None) => {}
    }
    serve_fallback(state, headers, uri, rel).await
}

/// Vite's htmlFallback: `/dir/` serves dir/index.html, `/page` serves
/// page.html; only appType `spa` then falls back to the root index.html.
async fn serve_fallback(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    uri: &Uri,
    rel: &str,
) -> Response {
    // The plugin host asked on behalf of a request that began inside it,
    // at the place of Vite's static and transform middlewares: nothing of
    // oj's own matched, and Vite serves its index page (and its 404) only
    // after the plugins' post-hook middlewares, so the host's stack goes on
    // past that place.
    if from_plugin_host(headers) {
        let mut missing =
            (StatusCode::NOT_FOUND, format!("oj: no such file: /{rel}")).into_response();
        missing
            .headers_mut()
            .insert("x-oj-unclaimed", HeaderValue::from_static("1"));
        return missing;
    }
    // Vite's indexHtml middleware serves no page to a module request.
    let page = !fetches_script(headers);
    if page && state.app_type != "custom" && accepts_html_fallback(headers) {
        let candidate = match html_fallback_candidate(rel) {
            Some(candidate) => match locate_served_file(state, &candidate) {
                Ok(file) => file,
                Err(resp) => return *resp,
            },
            None => None,
        };
        if let Some(page) = candidate {
            return match tokio::fs::read(&page).await {
                Ok(bytes) => {
                    serve_html(state, bytes, &format!("/{rel}"), &original_url(uri), &page).await
                }
                Err(_) => {
                    (StatusCode::NOT_FOUND, format!("oj: no such file: /{rel}")).into_response()
                }
            };
        }
    }
    if page && state.app_type == "spa" && is_spa_navigation(rel, headers) {
        return serve_index_html(state, &original_url(uri)).await;
    }
    (StatusCode::NOT_FOUND, format!("oj: no such file: /{rel}")).into_response()
}

/// Dispatches a located file by query and extension.
async fn serve_file(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    uri: &Uri,
    file: &Path,
    rel: &str,
) -> Response {
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    let query = uri.query();
    // An inline module the dev HTML transform lifted out of this page
    // (`/index.html?html-proxy&index=0.js`): Vite's html-inline-proxy plugin
    // resolves and loads it, then it compiles like any module.
    if ext == "html" {
        if let Some(q) = query.filter(|q| is_html_proxy(&format!("?{q}"))) {
            let url = url_of(&state.root, file);
            return serve_html_proxy(state, headers, &at_id_with_query(&url, q), &url).await;
        }
    }
    // A publicDir file is served verbatim, never compiled (Vite's servePublicMiddleware
    // runs before transform); only an explicit asset query still yields a module.
    let in_public = state
        .public_dir
        .as_deref()
        .is_some_and(|p| file.starts_with(p));
    // Vite's checkPublicFile: public when the request path names a file
    // under the public dir, so `/public/logo.png` is not `/logo.png`.
    let public_url = state
        .public_dir
        .as_deref()
        .is_some_and(|p| in_public && p.join(rel) == file);
    // `?inline` on a file Vite's asset plugin does not load (not an asset or
    // a stylesheet) is the plain module, as vite:asset's load filter has it.
    let asset_query = query_asset_kind(query)
        .filter(|kind| *kind != "inline" || is_style_ext(ext) || is_asset_path(&state.root, file));
    if let Some(kind) = asset_query {
        // An asset under `?no-inline` alone keeps that query on the url its
        // module exports (fileToDevUrl), so the page's `<img src>` fetches
        // the very url its import named. Vite's transformMiddleware takes
        // that request as a module only when it is an import (`?import`,
        // `Sec-Fetch-Dest: script`; isTransformRequest), and its static
        // middleware serves the file to anything else, under the clean url.
        // `?url`, `?raw`, `?inline` and the worker queries never reach the
        // page as a url, so they stay the module whoever asks.
        let no_inline_only =
            explicit_asset_kind(query).is_none() && is_asset_path(&state.root, file);
        if !no_inline_only {
            return serve_asset_query(state, file, ext, kind, query, public_url).await;
        }
        if wants_module_import(headers, query) {
            return vary_on_fetch_dest(
                serve_asset_query(state, file, ext, kind, query, public_url).await,
            );
        }
        // The file, with sirv's validators and byte ranges, as Vite's static
        // middlewares serve it (servePublicMiddleware, serveStaticMiddleware).
        // Never the bare asset route: an svg's would answer the url module
        // without the query, which a small svg inlines, the one thing
        // `?no-inline` says not to do.
        let response = match tokio::fs::metadata(file).await {
            Ok(meta) => crate::public_file_response(file, &meta, &Method::GET, headers).await,
            Err(err) => read_error(err),
        };
        return vary_on_fetch_dest(response);
    }
    if is_style_ext(ext) && !in_public {
        let mut response = vary_on_fetch_dest(serve_style(state, headers, file, query).await);
        response
            .headers_mut()
            .append(header::VARY, header::HeaderValue::from_static("accept"));
        return response;
    }
    if in_public {
        // A public asset a module imports by its url: Vite's
        // servePublicMiddleware steps aside for an import request (`?import`,
        // isImportRequest) and vite:asset's load answers it with the url
        // (checkPublicFile, fileToDevUrl), so the page gets a module where
        // the bare url is the image. An import the browser marks
        // `Sec-Fetch-Dest: script` is the same request, as it is for a bare
        // asset under the root (serve_bare_asset). Only an asset answers it;
        // a public script or stylesheet is the file, whatever asks.
        let asset = public_url && is_asset_path(&state.root, file);
        if asset && wants_module_import(headers, query) {
            return vary_on_fetch_dest(
                serve_asset_query(state, file, ext, "url", query, true).await,
            );
        }
        // Vite's servePublicMiddleware: the bytes, with sirv's validators
        // and byte ranges.
        let response = match tokio::fs::metadata(file).await {
            Ok(meta) => crate::public_file_response(file, &meta, &Method::GET, headers).await,
            Err(err) => read_error(err),
        };
        return if asset {
            vary_on_fetch_dest(response)
        } else {
            response
        };
    }
    if COMPILABLE.contains(&ext) || ext == "json" {
        let url = url_of(&state.root, file);
        return serve_compiled(state, file, &url, query, headers).await;
    }
    if ext == "svg" && has_query_flag(query, "react") {
        let url = format!("{}?react", url_of(&state.root, file));
        return serve_compiled(state, file, &url, None, headers).await;
    }
    // A module import of a file oj does not compile that a plugin's `load`
    // or `transform` filter claims (`.mdx` with an MDX plugin, an image under
    // a `?w=` query with an image plugin): Vite's transformMiddleware takes
    // every module request (`sec-fetch-dest: script`, `?import`) through
    // `transformRequest`, so the plugin's module is what the page gets,
    // whatever the extension; the same url fetched as a resource (`<img
    // src>`) is still the file, as its static middlewares serve it. A svg
    // has its own route below (svgr, else its url module).
    if !ext.eq_ignore_ascii_case("svg") && ext != "html" && wants_module_import(headers, query) {
        let url = url_of(&state.root, file);
        // The id the hooks see: the url with its query, minus the HMR stamp
        // and the `import` flag Vite's middleware strips (removeImportQuery).
        let query = without_import_flag(query);
        let id = match &query {
            Some(q) => {
                crate::hmr::joined_without_query_params(&url, q, crate::hmr::is_hmr_timestamp)
            }
            None => url.clone(),
        };
        if plugin_claims(state, file, &id) {
            return vary_on_fetch_dest(
                serve_compiled(state, file, &url, query.as_deref(), headers).await,
            );
        }
    }
    if ext.eq_ignore_ascii_case("svg") || is_importable_asset(&state.root, &file.to_string_lossy())
    {
        return vary_on_fetch_dest(serve_bare_asset(state, headers, file, ext, query).await);
    }
    serve_raw_file(state, headers, file, ext).await
}

/// A bare asset url is the file for an `<img src>` and its URL module for an
/// import the browser marks `Sec-Fetch-Dest: script`.
async fn serve_bare_asset(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    file: &Path,
    ext: &str,
    query: Option<&str>,
) -> Response {
    // A plain `.svg` import goes through the compile path so a configured svgr can
    // componentize it; unmatched svgs fall back to a URL asset there. The
    // import is known as Vite's transformMiddleware knows one
    // (isTransformRequest): by the `?import` mark the rewriter put on it or
    // by the browser's `Sec-Fetch-Dest: script`, and the mark comes off
    // before the hooks see the id (removeImportQuery). Anything else asking
    // for the bare url (`<img src>`, a fetch, a request with no fetch
    // metadata) gets the file, as Vite's static middleware serves it: the
    // `?import` url is the module's own, so the two bodies never share a
    // cache key.
    if ext.eq_ignore_ascii_case("svg") {
        if wants_module_import(headers, query) {
            let url = url_of(&state.root, file);
            let query = without_import_flag(query);
            if state.svg_may_be_componentized(file) {
                return serve_compiled(state, file, &url, query.as_deref(), headers).await;
            }
            // No plugin can componentize it: a module import of an svg (relative,
            // aliased or root-absolute) is its URL, like any other asset in Vite.
            return js_module_response(
                asset_module(file, &url, "url", &state.asset_urls, "client").await,
            );
        }
        return serve_raw_file(state, headers, file, ext).await;
    }
    if is_importable_asset(&state.root, &file.to_string_lossy())
        && wants_module_import(headers, query)
    {
        let url = url_of(&state.root, file);
        return js_module_response(
            asset_module(file, &url, "url", &state.asset_urls, "client").await,
        );
    }
    serve_raw_file(state, headers, file, ext).await
}

/// `?url`, `?raw`, `?inline`, `?worker`...: the file as a JS module.
async fn serve_asset_query(
    state: &Arc<ServerState>,
    file: &Path,
    ext: &str,
    kind: &str,
    query: Option<&str>,
    in_public: bool,
) -> Response {
    // A public file's url is its path under the public dir (`/logo.svg`,
    // Vite's checkPublicFile), not `/public/logo.svg`.
    let url = match state.public_dir.as_deref().filter(|_| in_public) {
        Some(p) => format!("/{}", file.strip_prefix(p).unwrap_or(file).display()),
        None => url_of(&state.root, file),
    };
    let url = match query {
        Some(q) => format!("{url}?{q}"),
        None => url,
    };
    let js = if kind == "inline" && is_style_ext(ext) {
        inline_css_module(state, file, &url).await
    } else {
        asset_module(file, &url, kind, &state.asset_urls, "client").await
    };
    js_module_response(js)
}

async fn serve_style(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    file: &Path,
    query: Option<&str>,
) -> Response {
    let url = url_of(&state.root, file);
    if has_query_flag(query, "direct")
        || accepts_css(headers)
        || (wants_raw_resource(headers) && !has_query_flag(query, "import"))
    {
        // `<link href>`, fetch() of a `?url` stylesheet, or `?direct`: compiled
        // CSS text, not the preprocessor source and not the JS wrapper. A
        // `<link>` is known by its `Accept: text/css` as well as by its
        // `Sec-Fetch-Dest`, as Vite's transformMiddleware knows it, since not
        // every stylesheet request has fetch metadata: a browser sends
        // `Sec-Fetch-*` only where the request's url is potentially
        // trustworthy (https, `localhost`, `127.0.0.1`, `[::1]`; not a LAN
        // address or a custom host name over plain http), Safari before 16.4
        // sends none, and a proxy may drop them. The `Accept` decides for
        // `?import` too (`/src/a.css?import` from a `<link>` is the sheet):
        // Vite's `removeImportQuery` runs before its `Accept` test.
        return serve_css_direct(state, file, &url).await;
    }
    serve_css_wrapper(state, file, &url).await
}

/// A file with no module treatment: html through the html pipeline, a
/// Tailwind entry compiled, anything else as-is, with sirv's validators and
/// byte ranges (`Cache-Control: no-cache`, a weak ETag, `Last-Modified`), as
/// Vite's serveStaticMiddleware serves a file under the root: a cache
/// between the browser and the server revalidates it instead of keeping a
/// copy on its own terms (a CDN keeps an image by its extension when the
/// response names no policy), and an unchanged file is a 304.
async fn serve_raw_file(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    file: &Path,
    ext: &str,
) -> Response {
    if ext != "html" && ext != "css" {
        return match tokio::fs::metadata(file).await {
            Ok(meta) => crate::public_file_response(file, &meta, &Method::GET, headers).await,
            Err(err) => read_error(err),
        };
    }
    let bytes = match tokio::fs::read(file).await {
        Ok(bytes) => bytes,
        Err(err) => return read_error(err),
    };
    match ext {
        "html" => {
            let url = url_of(&state.root, file);
            serve_html(state, bytes, &url, &url, file).await
        }
        "css" => {
            let source = String::from_utf8_lossy(&bytes).into_owned();
            if !is_tailwind_css(&source) {
                return ([(header::CONTENT_TYPE, "text/css")], source).into_response();
            }
            let url = url_of(&state.root, file);
            match compile_tailwind(state, file, &url, &source).await {
                Ok((css, _)) => (
                    [
                        (header::CONTENT_TYPE, "text/css"),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    css,
                )
                    .into_response(),
                Err(err) => {
                    send_error(state, &err);
                    (StatusCode::INTERNAL_SERVER_ERROR, format!("oj: {err}")).into_response()
                }
            }
        }
        _ => unreachable!("serve_raw_file reads html and css only"),
    }
}

fn read_error(err: std::io::Error) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("oj: read error: {err}"),
    )
        .into_response()
}

/// One url, two bodies picked by the request's `Sec-Fetch-Dest`: a cache must
/// key on it or it hands a module import the image bytes (or the reverse).
/// A stylesheet's body is picked by the request's `Accept` as well
/// (serve_style), and its response varies on that too.
fn vary_on_fetch_dest(mut response: Response) -> Response {
    response.headers_mut().append(
        header::VARY,
        header::HeaderValue::from_static("sec-fetch-dest"),
    );
    response
}

/// A no-cache JavaScript response.
fn js_response(code: impl IntoResponse) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        code,
    )
        .into_response()
}

fn js_module_response(js: Result<String, String>) -> Response {
    match js {
        Ok(js) => js_response(js),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("oj: {e}")).into_response(),
    }
}

/// `query` without the bare `import` flag (`?import`, `?w=72&import`), as
/// Vite's transform middleware strips it before the plugins see the id;
/// `None` once nothing else is left, the query itself when it has no flag.
fn without_import_flag(query: Option<&str>) -> Option<Cow<'_, str>> {
    let query = query?;
    if !query.split('&').any(is_import_flag) {
        return Some(Cow::Borrowed(query));
    }
    let kept: Vec<&str> = query.split('&').filter(|kv| !is_import_flag(kv)).collect();
    (!kept.is_empty()).then(|| Cow::Owned(kept.join("&")))
}

/// Whether the query has the bare `flag` key (`?direct`, `?import`, `?react`).
fn has_query_flag(query: Option<&str>, flag: &str) -> bool {
    query.is_some_and(|q| q.split('&').any(|kv| kv == flag))
}

pub(crate) async fn serve_compiled(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    serve_compiled_from(state, file, url, query, headers, None).await
}

/// [`serve_compiled`] for a module whose source a plugin `load` produced
/// (see [`ensure_module_from`]).
async fn serve_compiled_from(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    preloaded: Option<String>,
) -> Response {
    // Key and transform per full url incl. query (the same file yields per-query
    // variants), but the HMR `t=` buster is stripped: not part of module identity.
    let base_url = url;
    let url_with_query = match query {
        Some(q) => crate::hmr::joined_without_query_params(url, q, crate::hmr::is_hmr_timestamp),
        None => url.to_string(),
    };
    let url = url_with_query.as_str();
    let (_key, module) = match ensure_module_from(state, file, url, preloaded).await {
        Ok(pair) => pair,
        Err(err) => {
            send_error(state, &err);
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("oj: {err}")).into_response();
        }
    };

    // The body follows the request as well as the module: a classic script
    // gets the runtime env's values inline, at their generation of now, and
    // the HMR glue names the url with the query as it came. The last
    // request's validator is kept with the module under those inputs, so a
    // reload, which revalidates every module of the page with the same
    // inputs, is answered 304 with no body built or hashed. The body itself
    // is not kept: it is the module's code over again with its map in
    // base64, and the cache's budget is better spent on modules.
    let classic = crate::runtime_env::classic_script_request(headers);
    let env_generation = state.runtime_env.as_ref().map_or(0, |env| env.generation());
    let served = state
        .memory
        .lock()
        .unwrap()
        .served(url, &module, query, classic, env_generation);
    let (etag, body) = match served {
        Some(etag) => (etag, None),
        None => {
            let body = compiled_body(state, &module, base_url, url, query, classic);
            // The validator is the served body's, as Vite's is of its
            // transformed code (the transform result's `etag` hashes the
            // code it serves, the import analysis's HMR glue in it). Not the
            // compile key's: the key is of the compile's inputs (the source,
            // the url, the stamps of the imports and the settings), and the
            // output can change with none of them: an import that resolves
            // elsewhere once a package's `exports` moved a target (a
            // dependency of the workspace, after the restart its
            // package.json makes), or a glob whose matches changed. A
            // browser holding the old copy sent the key back, was answered
            // 304, and ran code that imported a path the server no longer
            // had. The whole body rather than the compiled code alone: the
            // glue, the env values a classic script gets inline and the map
            // are in it, so the tag follows each with no stamp of its own,
            // and an edit that moves only the map (a type annotation, which
            // the compile drops) reaches the browser, where Vite's `send`,
            // appending the map after its comparison, answers 304.
            //
            // A url with a query is validated too (`?import`, `?react`,
            // `?worker_file`), as Vite's `send` validates every transform
            // request. The HMR `t=` buster is a url the browser has no copy
            // of.
            let etag = crate::etag::weak_etag(&blake3::hash(body.as_bytes()).to_hex()[..16]);
            let etag = HeaderValue::from_str(&etag).expect("a weak etag is ASCII");
            state.memory.lock().unwrap().set_served(
                url,
                &module,
                ServedBody {
                    fingerprint: ServedFingerprint {
                        query: query.map(str::to_string),
                        classic,
                        env_generation,
                    },
                    etag: etag.clone(),
                },
            );
            (etag, Some(body))
        }
    };
    if crate::etag::not_modified(headers, etag.to_str().unwrap_or("")) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            ],
        )
            .into_response();
    }
    let body = body.unwrap_or_else(|| compiled_body(state, &module, base_url, url, query, classic));

    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/javascript"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            (header::ETAG, etag),
        ],
        body,
    )
        .into_response()
}

/// The body a compiled module is served as: the hot context and refresh
/// glue around its code, the runtime env's values where a classic script or
/// worker needs them inline, the worker prelude, and its map as a data url.
/// `url` is the module's url with the HMR stamp stripped, `query` the
/// request's own; `classic` whether a classic script asked.
fn compiled_body(
    state: &ServerState,
    module: &CachedModule,
    base_url: &str,
    url: &str,
    query: Option<&str>,
    classic: bool,
) -> String {
    // A classic script cannot hold the runtime env module's static import:
    // it gets the values inline.
    let inline_env = state
        .runtime_env
        .as_ref()
        .filter(|env| classic && env.imported_by(&module.code));
    // A `?worker_file&type=<type>` module gets vite:worker's env prelude; its
    // map moves down by the prelude's lines.
    let prelude = worker_file_prelude(
        url,
        &crate::start_dev_url_base(state.base.as_deref().unwrap_or("/")),
        &state.vite_env_js,
    );
    let (banner, glue) = if module.kind == "svelte" {
        (svelte_hot_glue(url, &state.oj_paths), String::new())
    } else {
        let ctx_predefined = module.hot.is_some();
        let banner = if ctx_predefined {
            // The module reads import.meta.hot itself: define the context before its
            // body runs; the refresh glue below REUSES it (a re-declare is a SyntaxError).
            let stamp = crate::hmr::is_hmr_timestamp;
            let full = match query {
                Some(q) if !q.is_empty() => {
                    crate::hmr::joined_without_query_params(base_url, q, stamp)
                }
                _ => base_url.to_string(),
            };
            svelte_hot_glue(&full, &state.oj_paths)
        } else {
            String::new()
        };
        let glue = hot_glue(
            base_url,
            query,
            module.is_boundary,
            ctx_predefined,
            &state.oj_paths,
        );
        (banner, glue)
    };
    let map_json: Option<Cow<'_, str>> = match (&prelude, &module.map_json) {
        (Some(p), Some(map)) => Some(Cow::Owned(shift_map_lines(map, p.matches('\n').count()))),
        (None, Some(map)) => Some(Cow::Borrowed(map)),
        (_, None) => None,
    };
    // One allocation for the whole body: the pieces, the prelude moved in
    // front after the env step, and the map's base64 (4 bytes per 3).
    let prelude_len = prelude.as_deref().map_or(0, str::len);
    let map_len = map_json
        .as_deref()
        .map_or(0, |map| MAP_COMMENT.len() + map.len().div_ceil(3) * 4 + 1);
    let capacity = prelude_len + banner.len() + module.code.len() + glue.len() + map_len;
    let mut body = String::with_capacity(capacity);
    body.push_str(&banner);
    body.push_str(&module.code);
    body.push_str(&glue);
    // A classic worker cannot hold the runtime env module's static import.
    if let Some(env) = &state.runtime_env {
        body = match inline_env {
            Some(env) => env.inlined(body),
            None => crate::runtime_env::worker_body(env, url, body),
        };
    }
    if let Some(prelude) = &prelude {
        body.insert_str(0, prelude);
    }
    if let Some(map) = &map_json {
        // Vite builds the data URL per send (genSourceMapUrl); caches retain
        // the raw JSON, 25% smaller than base64.
        use base64::Engine as _;
        body.push_str(MAP_COMMENT);
        base64::engine::general_purpose::STANDARD.encode_string(map.as_bytes(), &mut body);
        body.push('\n');
    }
    body
}

/// What precedes a served module's map (`oj_compiler::map_json_to_data_url`'s
/// prefix, after the comment).
const MAP_COMMENT: &str = "\n//# sourceMappingURL=data:application/json;base64,";

/// A source map whose generated code moved down `lines` lines.
pub(crate) fn shift_map_lines(map_json: &str, lines: usize) -> String {
    let Ok(mut map) = serde_json::from_str::<serde_json::Value>(map_json) else {
        return map_json.to_string();
    };
    if let Some(serde_json::Value::String(mappings)) = map.get_mut("mappings") {
        mappings.insert_str(0, &";".repeat(lines));
    }
    map.to_string()
}
