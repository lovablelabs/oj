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
    /// How long the forward waits for the response, and then for each chunk
    /// of the body, before it gives up on the attempt ([`IDLE_TIMEOUT`]).
    pub idle_timeout: Duration,
}

impl PreviewAssets {
    /// From the environment: `None` without an origin. An origin that is
    /// not an http(s) URL is `None` too, said once on stderr: the forward
    /// would otherwise be off with no word, every asset the SPA page again.
    pub fn from_knobs(knobs: &oj_env::Knobs) -> Option<Self> {
        let value = knobs.assets_origin.as_deref()?;
        let origin = reqwest::Url::parse(value)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some());
        let Some(origin) = origin else {
            crate::log_warn!(
                "preview", "the assets origin {value:?} is not an http(s) URL; uploaded assets are not forwarded"
            );
            return None;
        };
        Some(Self {
            origin,
            token: knobs.assets_token.clone(),
            idle_timeout: IDLE_TIMEOUT,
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

/// Not relayed to the browser: connection-level headers (the plugin's list,
/// less `content-length`, which holds since the body is relayed as sent) and
/// the preview host's cookies.
fn response_header_dropped(name: &header::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "set-cookie"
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
    // A bare `?` is no query (`parsed.search` was "").
    url.set_query(resolved.query().filter(|q| !q.is_empty()));
    if let Some(token) = token {
        // The sandbox's token as `URLSearchParams.set` put it: in the place
        // of the first one the page's URL carried, any other dropped, else
        // appended; the other pairs re-serialized as that did.
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut placed = false;
        for (name, value) in resolved.query_pairs() {
            if name == TOKEN_PARAM {
                if !placed {
                    pairs.push((TOKEN_PARAM.into(), token.into()));
                    placed = true;
                }
                continue;
            }
            pairs.push((name.into_owned(), value.into_owned()));
        }
        if !placed {
            pairs.push((TOKEN_PARAM.into(), token.into()));
        }
        url.set_query(None);
        url.query_pairs_mut().extend_pairs(pairs);
    }
    Some(url)
}

/// Forwards an asset route request to the preview host, without a body it
/// may carry (the route takes none); everything else goes on to the dev server.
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
    forward(
        state.http(),
        url,
        method,
        headers,
        &path,
        assets.idle_timeout,
    )
    .await
}

async fn forward(
    client: &reqwest::Client,
    url: reqwest::Url,
    method: Method,
    headers: HeaderMap,
    path: &str,
    idle_timeout: Duration,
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
        let upstream = match tokio::time::timeout(idle_timeout, sent).await {
            Ok(Ok(upstream)) => upstream,
            Ok(Err(e)) => {
                last_error = describe(e);
                continue;
            }
            Err(_) => {
                last_error = format!("idle for {}ms", idle_timeout.as_millis());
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
        let body = idle_limited(
            upstream.bytes_stream(),
            idle_timeout,
            format!("{path} -> {}", url.host_str().unwrap_or("?")),
        );
        let mut response = Response::new(Body::from_stream(body));
        *response.status_mut() = status;
        for (name, value) in upstream_headers.iter() {
            if !response_header_dropped(name) {
                response.headers_mut().append(name.clone(), value.clone());
            }
        }
        return response;
    }
    crate::log_error!(
        "preview",
        "preview asset {path} -> {} failed: {last_error}",
        url.host_str().unwrap_or("?")
    );
    StatusCode::BAD_GATEWAY.into_response()
}

/// A request error with its causes ("error sending request: tcp connect
/// error: Connection refused"), without the URL reqwest's own text carries:
/// it is the request's, token included, and this goes to the dev server's log.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(c) = cause {
        text.push_str(": ");
        text.push_str(&c.to_string());
        cause = c.source();
    }
    text
}

/// The upstream body, ended with an error when no chunk arrives for
/// `idle_timeout` or the upstream breaks off: an upstream that stalls
/// mid-body must end the browser's response rather than leave it open. Said
/// on stderr with `what` (path and host), as the failure before the
/// response is.
fn idle_limited(
    stream: impl futures_util::Stream<Item = Result<axum::body::Bytes, reqwest::Error>> + Send + 'static,
    idle_timeout: Duration,
    what: String,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send + 'static {
    let broke_off = move |why: String| {
        crate::log_warn!("preview", "preview asset {what} broke off: {why}");
        std::io::Error::other(why)
    };
    futures_util::stream::unfold(Some(Box::pin(stream)), move |stream| {
        let broke_off = broke_off.clone();
        async move {
            let mut stream = stream?;
            match tokio::time::timeout(idle_timeout, stream.next()).await {
                Ok(Some(Ok(chunk))) => Some((Ok(chunk), Some(stream))),
                Ok(Some(Err(e))) => Some((Err(broke_off(describe(e))), None)),
                Ok(None) => None,
                Err(_) => Some((
                    Err(broke_off(format!(
                        "idle for {}ms",
                        idle_timeout.as_millis()
                    ))),
                    None,
                )),
            }
        }
    })
}
