// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A project's uploaded assets (`/__l5e/assets-v1/<id>/<file>`) are served
//! by its preview host, not by the dev server. A page loaded from the dev
//! server directly gets them forwarded there, with the asset token the
//! sandbox holds, so the SPA fallback never answers an asset URL with
//! `index.html`. On when `OJ_ASSETS_ORIGIN` (else `LOVABLE_PREVIEW_HOST`) is
//! set; see [`PreviewAssets`].

use std::time::Duration;

use futures_util::StreamExt;

use super::*;

#[cfg(test)]
#[path = "preview_assets_tests.rs"]
mod tests;

/// Where the project's uploaded assets are served from.
#[derive(Debug, Clone)]
pub struct PreviewAssets {
    /// The preview host's origin (`OJ_ASSETS_ORIGIN`, else `LOVABLE_PREVIEW_HOST`).
    pub origin: reqwest::Url,
    /// `OJ_ASSETS_TOKEN` (else `LOVABLE_PREVIEW_TOKEN`): sent as
    /// `__lovable_token`, in place of the cookies the forward drops.
    pub token: Option<String>,
}

impl PreviewAssets {
    /// From the environment: `None` without an origin, or with one that is
    /// not a URL.
    pub fn from_knobs(knobs: &oj_env::Knobs) -> Option<Self> {
        let origin = reqwest::Url::parse(knobs.assets_origin.as_deref()?).ok()?;
        Some(Self {
            origin,
            token: knobs.assets_token.clone(),
        })
    }
}

const ASSET_PREFIX: &str = "/__l5e/assets-v1/";
const TOKEN_PARAM: &str = "__lovable_token";
/// Asset requests are GET or HEAD with no body, so one that failed to
/// connect or got a gateway error is sent again, after these delays.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(200), Duration::from_millis(600)];
/// A connection idle this long is dropped: before the response it is retried
/// like a connection error, during the body it ends the browser's response.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Not sent upstream: connection-level headers, the dev server's host and
/// the browser's cookies for it.
fn request_header_dropped(name: &header::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "cookie"
    )
}

/// Not relayed to the browser: connection-level headers and the preview
/// host's cookies.
fn response_header_dropped(name: &header::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "set-cookie"
    )
}

/// The URL to request upstream, or `None` when `path_and_query` is not the
/// asset route: exactly an id and a file name, once dot segments are
/// resolved (`/__l5e/assets-v1/../x` or a deeper path would otherwise carry
/// the token to another route).
pub(crate) fn upstream_url(
    origin: &reqwest::Url,
    path_and_query: &str,
    token: Option<&str>,
) -> Option<reqwest::Url> {
    static ROUTE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let route = ROUTE.get_or_init(|| {
        regex::Regex::new(r"^/__l5e/assets-v1/[^/]+/[^/]+$").expect("asset route regex")
    });
    let resolved = reqwest::Url::parse("http://placeholder.invalid")
        .ok()?
        .join(path_and_query)
        .ok()?;
    if !route.is_match(resolved.path()) {
        return None;
    }
    let mut url = origin.clone();
    url.set_path(resolved.path());
    url.set_query(resolved.query());
    if let Some(token) = token {
        url.query_pairs_mut().append_pair(TOKEN_PARAM, token);
    }
    Some(url)
}

/// Forwards an asset route request to the preview host; everything else,
/// and a request with a body, goes on to the dev server.
pub(crate) async fn preview_assets_middleware(
    State(state): State<Arc<ServerState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(assets) = state.preview_assets.as_ref() else {
        return next.run(req).await;
    };
    let path = req.uri().path();
    let asset_method = req.method() == Method::GET || req.method() == Method::HEAD;
    if !path.starts_with(ASSET_PREFIX) || !asset_method {
        return next.run(req).await;
    }
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(path);
    let Some(url) = upstream_url(&assets.origin, path_and_query, assets.token.as_deref()) else {
        return next.run(req).await;
    };
    let method = req.method().clone();
    let path = path.to_string();
    let mut headers = HeaderMap::new();
    for (name, value) in req.headers() {
        if !request_header_dropped(name) {
            headers.append(name.clone(), value.clone());
        }
    }
    drop(req);
    forward(&state.http, url, method, headers, &path).await
}

async fn forward(
    client: &reqwest::Client,
    url: reqwest::Url,
    method: Method,
    headers: HeaderMap,
    path: &str,
) -> Response {
    let mut last_error = String::new();
    for attempt in 0..=RETRY_DELAYS.len() {
        if attempt > 0 {
            tokio::time::sleep(RETRY_DELAYS[attempt - 1]).await;
        }
        let sent = client
            .request(method.clone(), url.clone())
            .headers(headers.clone())
            .send();
        let upstream = match tokio::time::timeout(IDLE_TIMEOUT, sent).await {
            Ok(Ok(upstream)) => upstream,
            Ok(Err(e)) => {
                last_error = e.to_string();
                continue;
            }
            Err(_) => {
                last_error = format!("idle for {}ms", IDLE_TIMEOUT.as_millis());
                continue;
            }
        };
        let status = upstream.status();
        if (502..=504).contains(&status.as_u16()) && attempt < RETRY_DELAYS.len() {
            last_error = format!("status {}", status.as_u16());
            continue;
        }
        // A redirect from the preview host echoes the request URL, token
        // included, in Location: the browser is told no more than "refused".
        if upstream.headers().contains_key(header::LOCATION) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let upstream_headers = upstream.headers().clone();
        let mut response = Response::new(Body::from_stream(idle_limited(upstream.bytes_stream())));
        *response.status_mut() = status;
        for (name, value) in upstream_headers.iter() {
            if !response_header_dropped(name) {
                response.headers_mut().append(name.clone(), value.clone());
            }
        }
        return response;
    }
    eprintln!(
        "oj: warning: preview asset {path} -> {} failed: {last_error}",
        url.host_str().unwrap_or("?")
    );
    StatusCode::BAD_GATEWAY.into_response()
}

/// The upstream body, ended with an error when no chunk arrives for
/// [`IDLE_TIMEOUT`]: an upstream that stalls mid-body must end the browser's
/// response rather than leave it open.
fn idle_limited(
    stream: impl futures_util::Stream<Item = Result<axum::body::Bytes, reqwest::Error>> + Send + 'static,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send + 'static {
    futures_util::stream::unfold(Some(Box::pin(stream)), |stream| async move {
        let mut stream = stream?;
        match tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
            Ok(Some(Ok(chunk))) => Some((Ok(chunk), Some(stream))),
            Ok(Some(Err(e))) => Some((Err(std::io::Error::other(e)), None)),
            Ok(None) => None,
            Err(_) => Some((Err(std::io::Error::other("upstream idle")), None)),
        }
    })
}
