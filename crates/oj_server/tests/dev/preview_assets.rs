// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Uploaded assets under `/__l5e/assets-v1/` go to the preview host (an
//! upstream standing in for it here), the token in the query and no cookies
//! either way; every other request, and a path that resolves off the route,
//! goes on to the dev server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request};

use crate::{App, Server, INDEX_HTML};

/// What the upstream saw of one request.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    method: String,
    url: String,
    host: Option<String>,
    cookie: Option<String>,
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
    let mut dev = app.dev();
    dev.preview_assets = Some(oj_server::PreviewAssets {
        origin: format!("http://127.0.0.1:{port}").parse().unwrap(),
        token: Some("tok".into()),
    });
    crate::serve(dev).await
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
    // A port nothing listens on.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let app = App::new(&files());
    let server = forwarding(&app, port).await;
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
