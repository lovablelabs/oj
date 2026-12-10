// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Uploaded assets under `/__l5e/assets-v1/` go to the preview host (an
//! upstream standing in for it here), the token in the query and no cookies
//! either way; every other request, and a path that resolves off the route,
//! goes on to the dev server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::util::ServiceExt;

use crate::{App, Server, INDEX_HTML};

/// What the upstream saw of one request.
#[derive(Debug, Clone, PartialEq, Default)]
struct Seen {
    method: String,
    url: String,
    host: Option<String>,
    cookie: Option<String>,
    /// The browser's conditional, range and encoding headers, and its
    /// referer: forwarded as the plugin forwarded them.
    range: Option<String>,
    if_none_match: Option<String>,
    accept_encoding: Option<String>,
    referer: Option<String>,
    /// Never forwarded: the forward sends no body.
    content_length: Option<String>,
    transfer_encoding: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// An upstream that records every request and answers with `respond`.
async fn upstream(
    log: Log,
    respond: impl Fn(usize) -> axum::response::Response + Clone + Send + Sync + 'static,
) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().fallback(move |req: Request<Body>| {
        let log = Arc::clone(&log);
        let count = Arc::clone(&count);
        let respond = respond.clone();
        async move {
            let header = |name: &str| {
                req.headers()
                    .get(name)
                    .map(|v| v.to_str().unwrap().to_string())
            };
            log.lock().unwrap().push(Seen {
                method: req.method().to_string(),
                url: req.uri().to_string(),
                host: header("host"),
                cookie: header("cookie"),
                range: header("range"),
                if_none_match: header("if-none-match"),
                accept_encoding: header("accept-encoding"),
                referer: header("referer"),
                content_length: header("content-length"),
                transfer_encoding: header("transfer-encoding"),
            });
            respond(count.fetch_add(1, Ordering::SeqCst))
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

fn webp() -> axum::response::Response {
    axum::response::Response::builder()
        .header(header::CONTENT_TYPE, "image/webp")
        .header(header::SET_COOKIE, "lovable-auth=secret; HttpOnly")
        .body(Body::from("WEBP"))
        .unwrap()
}

fn status(code: u16) -> axum::response::Response {
    axum::response::Response::builder()
        .status(code)
        .body(Body::empty())
        .unwrap()
}

fn files() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "package.json",
            r#"{"name":"preview-assets-app","version":"1.0.0"}"#,
        ),
        ("src/main.js", "console.log('hi')\n"),
        ("index.html", INDEX_HTML),
    ]
}

/// A dev server forwarding to `http://127.0.0.1:{port}` with token `tok`.
async fn forwarding(app: &App, port: u16) -> Server {
    forwarding_within(app, port, Duration::from_secs(15)).await
}

/// [`forwarding`] with `idle` as the wait for a response and for each chunk.
async fn forwarding_within(app: &App, port: u16, idle: Duration) -> Server {
    let mut dev = app.dev();
    dev.preview_assets = Some(oj_server::PreviewAssets {
        origin: format!("http://127.0.0.1:{port}").parse().unwrap(),
        token: Some("tok".into()),
        idle_timeout: idle,
    });
    crate::serve(dev).await
}

/// A raw upstream: `handle` gets each accepted connection and its ordinal,
/// so a test can hold, cut or reset a connection as a real server might.
async fn raw_upstream<F, Fut>(handle: F) -> (u16, Arc<AtomicUsize>)
where
    F: Fn(tokio::net::TcpStream, usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    let handle = Arc::new(handle);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let n = count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(handle(stream, n));
        }
    });
    (port, accepted)
}

/// Reads the request head off `stream` (the forward sends no body).
async fn read_head(stream: &mut tokio::net::TcpStream) {
    read_head_text(stream).await;
}

/// [`read_head`], giving the head's text.
async fn read_head_text(stream: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
            break;
        }
        buf.push(byte[0]);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// The response to an asset request as the router gives it, body unread.
async fn raw_get(server: &Server, path: &str) -> axum::response::Response {
    let req = Request::get(path)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    server.built.router.clone().oneshot(req).await.unwrap()
}

fn with_cookie(path: &str) -> Request<Body> {
    Request::get(path)
        .header(header::COOKIE, "session=1")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_asset_request_reaches_the_preview_host_with_the_token_and_no_cookie() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| webp()).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server
        .request(with_cookie("/__l5e/assets-v1/abc/logo.webp?width=64"))
        .await;
    assert_eq!((res.status, res.body.as_str()), (200, "WEBP"));
    assert_eq!(res.headers.get(header::CONTENT_TYPE).unwrap(), "image/webp");
    assert!(
        res.headers.get(header::SET_COOKIE).is_none(),
        "the preview host's cookie is not relayed: {:?}",
        res.headers
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec![Seen {
            method: "GET".into(),
            url: "/__l5e/assets-v1/abc/logo.webp?width=64&__lovable_token=tok".into(),
            host: Some(format!("127.0.0.1:{port}")),
            cookie: None,
            ..Default::default()
        }]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_head_request_is_forwarded_too() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| webp()).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server
        .request(
            Request::head("/__l5e/assets-v1/abc/logo.webp")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers.get(header::CONTENT_TYPE).unwrap(), "image/webp");
    assert_eq!(log.lock().unwrap()[0].method, "HEAD");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_off_the_route_and_another_method_go_to_the_dev_server() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| webp()).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    for path in [
        "/__l5e/assets-v1/../secret",
        "/__l5e/assets-v1/abc/../../x",
        "/__l5e/assets-v1/abc/dir/file.png",
        "/__l5e/assets-v1/abc",
    ] {
        let res = server.get(path).await;
        assert_ne!(res.body, "WEBP", "{path} was forwarded");
    }
    let res = server
        .request(
            Request::post("/__l5e/assets-v1/abc/logo.webp")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_ne!(res.body, "WEBP", "a POST was forwarded");
    assert!(
        log.lock().unwrap().is_empty(),
        "the upstream saw: {:?}",
        log.lock().unwrap()
    );
    // The page itself is the dev server's.
    assert!(server.text("/").await.contains("<!doctype html>"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_is_answered_401_without_its_location() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| {
        axum::response::Response::builder()
            .status(302)
            .header(header::LOCATION, "https://p.example.test/login?next=/x")
            .header(header::SET_COOKIE, "lovable-auth=secret")
            .body(Body::empty())
            .unwrap()
    })
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!(res.status, 401);
    assert!(
        res.headers.get(header::LOCATION).is_none(),
        "{:?}",
        res.headers
    );
    assert!(
        res.headers.get(header::SET_COOKIE).is_none(),
        "{:?}",
        res.headers
    );
    assert_eq!(res.body, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_error_is_retried() {
    let log: Log = Arc::default();
    let port = upstream(
        Arc::clone(&log),
        |n| if n == 0 { status(503) } else { webp() },
    )
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!((res.status, res.body.as_str()), (200, "WEBP"));
    assert_eq!(log.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_error_that_persists_is_answered_as_sent() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| status(503)).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!(res.status, 503);
    assert_eq!(log.lock().unwrap().len(), 3, "two retries");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_preview_host_answers_502_not_index_html() {
    // Port 1: nothing listens there, and no test's upstream can take it.
    let app = App::new(&files());
    let server = forwarding(&app, 1).await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!(res.status, 502);
    assert!(!res.body.contains("<!doctype html>"), "{}", res.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_preview_host_nothing_is_forwarded() {
    let app = App::new(&files());
    let server = app.serve().await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_ne!(res.status, 502);
    assert_ne!(res.body, "WEBP");
}

// HEAD gets the preview host's headers, `content-length` among them, and
// no body.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_request_keeps_the_content_length_with_no_body() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| webp()).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server
        .request(
            Request::head("/__l5e/assets-v1/abc/logo.webp")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers.get(header::CONTENT_LENGTH).unwrap(), "4");
    assert_eq!(res.body, "");
}

// The preview host's headers and bytes come through as sent: an encoded
// body keeps its `content-encoding` and `content-length` (the client
// decompresses nothing), and `etag` / `cache-control` let the browser cache.
#[tokio::test(flavor = "multi_thread")]
async fn the_response_is_relayed_as_the_preview_host_sent_it() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| {
        axum::response::Response::builder()
            .header(header::CONTENT_TYPE, "image/svg+xml")
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::ETAG, "\"v1\"")
            .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
            .body(Body::from(&b"\x1f\x8b\x08\x00gzipped"[..]))
            .unwrap()
    })
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = raw_get(&server, "/__l5e/assets-v1/abc/logo.svg").await;
    assert_eq!(res.status(), 200);
    let headers = res.headers().clone();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], &b"\x1f\x8b\x08\x00gzipped"[..]);
    assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "gzip");
    assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), "11");
    assert_eq!(headers.get(header::ETAG).unwrap(), "\"v1\"");
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=31536000, immutable"
    );
}

// A 304 for a conditional request is the preview host's answer, not a
// redirect: relayed with its `etag`.
#[tokio::test(flavor = "multi_thread")]
async fn a_not_modified_passes_through() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| {
        axum::response::Response::builder()
            .status(304)
            .header(header::ETAG, "\"v1\"")
            .body(Body::empty())
            .unwrap()
    })
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server
        .request(
            Request::get("/__l5e/assets-v1/abc/logo.webp")
                .header(header::IF_NONE_MATCH, "\"v1\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, 304);
    assert_eq!(res.headers.get(header::ETAG).unwrap(), "\"v1\"");
}

// A token the page's URL carried is replaced where it stood by the sandbox's,
// the other parameters kept, as the plugin's `URLSearchParams.set` did.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_in_the_page_s_url_is_replaced() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| webp()).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server
        .get("/__l5e/assets-v1/abc/logo.webp?__lovable_token=old&w=1")
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        log.lock().unwrap()[0].url,
        "/__l5e/assets-v1/abc/logo.webp?__lovable_token=tok&w=1"
    );
}

// An encoded dot segment through the server: resolved before the match, so
// it is never forwarded (the in-process client sends the URI as written).
#[tokio::test(flavor = "multi_thread")]
async fn an_encoded_dot_segment_never_reaches_the_preview_host() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| webp()).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    for path in [
        "/__l5e/assets-v1/%2e%2e/documents/secrets.pdf",
        "/__l5e/assets-v1/abc/%2e%2e/%2e%2e/x",
    ] {
        let res = server.get(path).await;
        assert_ne!(res.body, "WEBP", "{path} was forwarded");
    }
    assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
}

// The host check runs first, as Vite's does before a plugin's middleware: a
// request with a foreign Host is refused before anything is forwarded.
#[tokio::test(flavor = "multi_thread")]
async fn the_host_check_comes_before_the_forward() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| webp()).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server
        .request(
            Request::get("/__l5e/assets-v1/abc/logo.webp")
                .header(header::HOST, "evil.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, 403);
    assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
}

// A preview host that accepts and never answers: each attempt is given the
// idle wait, then the request is answered 502, not left open.
#[tokio::test(flavor = "multi_thread")]
async fn a_preview_host_that_never_answers_is_retried_then_502() {
    let (port, accepted) = raw_upstream(|mut stream, _| async move {
        read_head(&mut stream).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
    })
    .await;
    let app = App::new(&files());
    let server = forwarding_within(&app, port, Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!(res.status, 502);
    assert_eq!(accepted.load(Ordering::SeqCst), 3, "two retries");
    // Three waits of 200 ms, and the 200 ms and 600 ms before the retries.
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1400) && elapsed < Duration::from_secs(5),
        "{elapsed:?}"
    );
}

// A connection the preview host drops before answering is retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_is_retried() {
    let (port, accepted) = raw_upstream(|mut stream, n| async move {
        read_head(&mut stream).await;
        if n == 0 {
            drop(stream);
            return;
        }
        let _ = stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: image/webp\r\ncontent-length: 4\r\n\r\nWEBP",
            )
            .await;
    })
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!((res.status, res.body.as_str()), (200, "WEBP"));
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
}

// A body the preview host cuts short ends the browser's response with an
// error, never as a complete shorter asset.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_cut_off_upstream_ends_the_response_with_an_error() {
    let (port, _) = raw_upstream(|mut stream, _| async move {
        read_head(&mut stream).await;
        let _ = stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: image/webp\r\ncontent-length: 100\r\n\r\nWEBP",
            )
            .await;
        drop(stream);
    })
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = raw_get(&server, "/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!(res.status(), 200);
    let body = tokio::time::timeout(
        Duration::from_secs(10),
        axum::body::to_bytes(res.into_body(), usize::MAX),
    )
    .await
    .expect("the body ends");
    assert!(body.is_err(), "a short body read as complete: {body:?}");
}

// A body the preview host stalls mid-way ends the same way once the idle
// wait passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_that_stalls_upstream_ends_the_response() {
    let (port, _) = raw_upstream(|mut stream, _| async move {
        read_head(&mut stream).await;
        let _ = stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: image/webp\r\ncontent-length: 100\r\n\r\nWEBP",
            )
            .await;
        tokio::time::sleep(Duration::from_secs(60)).await;
    })
    .await;
    let app = App::new(&files());
    let server = forwarding_within(&app, port, Duration::from_millis(200)).await;
    let res = raw_get(&server, "/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!(res.status(), 200);
    let started = std::time::Instant::now();
    let body = tokio::time::timeout(
        Duration::from_secs(10),
        axum::body::to_bytes(res.into_body(), usize::MAX),
    )
    .await
    .expect("the body ends");
    assert!(body.is_err(), "{body:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

// The browser's conditional, range and encoding headers and its referer go
// upstream, as the plugin forwarded them; a body's framing headers do not,
// since the forward sends none. A 206 comes back with its range.
#[tokio::test(flavor = "multi_thread")]
async fn the_browser_s_request_headers_go_upstream_but_a_body_s_framing_does_not() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| {
        axum::response::Response::builder()
            .status(206)
            .header(header::CONTENT_RANGE, "bytes 0-1/4")
            .body(Body::from("WE"))
            .unwrap()
    })
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let res = server
        .request(
            Request::get("/__l5e/assets-v1/abc/logo.webp")
                .header(header::RANGE, "bytes=0-1")
                .header(header::IF_NONE_MATCH, "\"v1\"")
                .header(header::ACCEPT_ENCODING, "gzip, br")
                .header(header::REFERER, "http://localhost:8080/")
                .header(header::CONTENT_LENGTH, "3")
                .body(Body::from("abc"))
                .unwrap(),
        )
        .await;
    assert_eq!((res.status, res.body.as_str()), (206, "WE"));
    assert_eq!(
        res.headers.get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-1/4"
    );
    let seen = &log.lock().unwrap()[0];
    assert_eq!(seen.range.as_deref(), Some("bytes=0-1"));
    assert_eq!(seen.if_none_match.as_deref(), Some("\"v1\""));
    assert_eq!(seen.accept_encoding.as_deref(), Some("gzip, br"));
    assert_eq!(seen.referer.as_deref(), Some("http://localhost:8080/"));
    assert_eq!(seen.content_length, None);
    assert_eq!(seen.transfer_encoding, None);
}

// A conditional request is answered by the preview host, which sees the
// browser's validator: 304 on a match, the asset otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_conditional_request_reaches_the_preview_host_with_its_validator() {
    let (port, _) = raw_upstream(|mut stream, _| async move {
        let head = read_head_text(&mut stream).await;
        let reply = if head.to_ascii_lowercase().contains("if-none-match: \"v1\"") {
            "HTTP/1.1 304 Not Modified\r\netag: \"v1\"\r\n\r\n".to_string()
        } else {
            "HTTP/1.1 200 OK\r\netag: \"v1\"\r\ncontent-length: 4\r\n\r\nWEBP".to_string()
        };
        let _ = stream.write_all(reply.as_bytes()).await;
    })
    .await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    let fresh = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!((fresh.status, fresh.body.as_str()), (200, "WEBP"));
    let cached = server
        .request(
            Request::get("/__l5e/assets-v1/abc/logo.webp")
                .header(header::IF_NONE_MATCH, "\"v1\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!((cached.status, cached.body.as_str()), (304, ""));
}

// Any answer carrying `Location` is a redirect for the forward (201, 300
// too), as for the plugin: 401 and nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn any_status_with_a_location_is_answered_401() {
    for code in [201u16, 300, 307] {
        let log: Log = Arc::default();
        let port = upstream(Arc::clone(&log), move |_| {
            axum::response::Response::builder()
                .status(code)
                .header(header::LOCATION, "/x?__lovable_token=tok")
                .body(Body::from("created"))
                .unwrap()
        })
        .await;
        let app = App::new(&files());
        let server = forwarding(&app, port).await;
        let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
        assert_eq!((res.status, res.body.as_str()), (401, ""), "{code}");
        assert!(res.headers.get(header::LOCATION).is_none(), "{code}");
    }
}

// A 500 is the preview host's answer, relayed at once; a gateway status on
// the last attempt is relayed with its body; a second retry can succeed.
#[tokio::test(flavor = "multi_thread")]
async fn only_gateway_statuses_are_retried_and_the_last_is_relayed_whole() {
    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| status(500)).await;
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
    assert_eq!(
        server.get("/__l5e/assets-v1/abc/logo.webp").await.status,
        500
    );
    assert_eq!(log.lock().unwrap().len(), 1, "no retry on a 500");

    let log: Log = Arc::default();
    let port = upstream(Arc::clone(&log), |_| {
        axum::response::Response::builder()
            .status(503)
            .body(Body::from("busy"))
            .unwrap()
    })
    .await;
    let server = forwarding(&app, port).await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!((res.status, res.body.as_str()), (503, "busy"));
    assert_eq!(log.lock().unwrap().len(), 3);

    let log: Log = Arc::default();
    let port = upstream(
        Arc::clone(&log),
        |n| if n < 2 { status(502) } else { webp() },
    )
    .await;
    let server = forwarding(&app, port).await;
    let res = server.get("/__l5e/assets-v1/abc/logo.webp").await;
    assert_eq!((res.status, res.body.as_str()), (200, "WEBP"));
    assert_eq!(log.lock().unwrap().len(), 3, "the second retry succeeded");
}
