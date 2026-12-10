// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The asset forward on a spawned `oj dev`, switched on by the environment
//! alone: `OJ_ASSETS_ORIGIN` and `OJ_ASSETS_TOKEN`, or the names a Lovable
//! sandbox sets (`LOVABLE_PREVIEW_HOST`, `LOVABLE_PREVIEW_TOKEN`, the host
//! over https), on a plain app and on a TanStack Start app; and what the
//! dev server's log says, and never says, when the preview host fails.

#[allow(dead_code)]
mod start_app;

use std::path::PathBuf;

use start_app::Server;

/// A plain app; left in the temp dir.
fn plain_app(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("oj-assets-env-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"assets-env-app","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><html><head><title>t</title></head><body>hi</body></html>",
    )
    .unwrap();
    root
}

/// An upstream standing in for the preview host: answers `UP:<path>` with
/// the request's `cookie` header value after `;cookie=`, and counts the
/// connections it took.
fn upstream() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = std::sync::Arc::clone(&accepted);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = head.split_whitespace().nth(1).unwrap_or("?").to_string();
            let cookie = head
                .lines()
                .find_map(|l| l.strip_prefix("cookie: "))
                .unwrap_or("none")
                .trim()
                .to_string();
            let body = format!("UP:{path};cookie={cookie}");
            let _ = std::io::Write::write_all(
                &mut stream,
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: image/webp\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    (port, accepted)
}

fn asset(server: &Server) -> (u16, String) {
    server.request(
        "GET",
        "/__l5e/assets-v1/abc/logo.webp?w=64",
        &[("cookie", "session=1".to_string())],
    )
}

#[test]
fn oj_s_own_names_switch_the_forward_on() {
    let (up, _) = upstream();
    let root = plain_app("own-names");
    let server = Server::oj_dev_with(
        &root,
        &[
            ("OJ_ASSETS_ORIGIN", &format!("http://127.0.0.1:{up}")),
            ("OJ_ASSETS_TOKEN", "tok.en"),
        ],
    );
    assert_eq!(
        asset(&server),
        (
            200,
            "UP:/__l5e/assets-v1/abc/logo.webp?w=64&__lovable_token=tok.en;cookie=none".into()
        )
    );
    // A deeper path is off the route: the dev server answers it (a 404 for a
    // file it does not have), the upstream never sees it.
    let (status, body) = server.request("GET", "/__l5e/assets-v1/abc/dir/x.png", &[]);
    assert_eq!(status, 404, "{body}");
    assert!(!body.starts_with("UP:"), "{body}");
}

// The sandbox's names alone switch the forward on, the host over https: a
// plain socket in its place refuses the handshake, so every attempt fails
// and the request is 502, never the page. oj's names win over them.
#[test]
fn the_sandbox_s_names_switch_the_forward_on_over_https() {
    let (up, accepted) = upstream();
    let root = plain_app("sandbox-names");
    let server = Server::oj_dev_with(
        &root,
        &[
            ("LOVABLE_PREVIEW_HOST", &format!("127.0.0.1:{up}")),
            ("LOVABLE_PREVIEW_TOKEN", "tok.en"),
        ],
    );
    let (status, body) = asset(&server);
    assert_eq!((status, body.as_str()), (502, ""));
    assert_eq!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "two retries"
    );
    assert!(
        server.logs("preview asset /__l5e/assets-v1/abc/logo.webp -> 127.0.0.1 failed"),
        "{}",
        server.output()
    );

    let (up, _) = upstream();
    let root = plain_app("own-names-first");
    let server = Server::oj_dev_with(
        &root,
        &[
            ("OJ_ASSETS_ORIGIN", &format!("http://127.0.0.1:{up}")),
            ("OJ_ASSETS_TOKEN", "own"),
            ("LOVABLE_PREVIEW_HOST", "127.0.0.1:1"),
            ("LOVABLE_PREVIEW_TOKEN", "tok.en"),
        ],
    );
    assert_eq!(
        asset(&server),
        (
            200,
            "UP:/__l5e/assets-v1/abc/logo.webp?w=64&__lovable_token=own;cookie=none".into()
        )
    );
}

// The dev server's log names the asset and the host when the preview host
// cannot be reached, and never the token.
#[test]
fn the_token_never_reaches_the_log() {
    // Port 1: nothing listens there, and no test's upstream can take it.
    let closed = 1;
    let root = plain_app("token-log");
    let server = Server::oj_dev_with(
        &root,
        &[
            ("OJ_ASSETS_ORIGIN", &format!("http://127.0.0.1:{closed}")),
            ("OJ_ASSETS_TOKEN", "sekret"),
        ],
    );
    assert_eq!(asset(&server).0, 502);
    let output = server.output();
    assert!(
        server.logs("preview asset /__l5e/assets-v1/abc/logo.webp -> 127.0.0.1 failed"),
        "{output}"
    );
    // With its cause, as the plugin's log line had it.
    assert!(output.contains("refused"), "{output}");
    assert!(!output.contains("sekret"), "{output}");
}

// A sandbox host value that carries a scheme goes as written: an https one
// is the same origin, anything else is reported at boot, not dropped.
#[test]
fn a_sandbox_host_with_a_scheme_is_judged_as_an_origin() {
    let root = plain_app("scheme-host");
    let server = Server::oj_dev_with(&root, &[("LOVABLE_PREVIEW_HOST", "ftp://p.example.test")]);
    let (status, body) = asset(&server);
    assert_ne!(status, 502, "{body}");
    assert!(
        server
            .output()
            .contains("the assets origin \"ftp://p.example.test\" is not an http(s) URL"),
        "{}",
        server.output()
    );

    let (up, accepted) = upstream();
    let root = plain_app("https-host");
    let server = Server::oj_dev_with(
        &root,
        &[("LOVABLE_PREVIEW_HOST", &format!("https://127.0.0.1:{up}"))],
    );
    assert_eq!(
        asset(&server).0,
        502,
        "a plain socket refuses the TLS handshake"
    );
    assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 3);
}

// HEAD over a real socket: the preview host's headers, no body.
#[test]
fn a_head_request_over_the_wire_has_the_headers_and_no_body() {
    let (up, _) = upstream();
    let root = plain_app("head-wire");
    let server = Server::oj_dev_with(
        &root,
        &[("OJ_ASSETS_ORIGIN", &format!("http://127.0.0.1:{up}"))],
    );
    let (status, headers, body) = server.fetch("HEAD", "/__l5e/assets-v1/abc/logo.webp", &[]);
    assert_eq!(status, 200);
    assert!(body.is_empty(), "{body:?}");
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map(|(_, value)| value.as_str());
    let expected = "UP:/__l5e/assets-v1/abc/logo.webp;cookie=none"
        .len()
        .to_string();
    assert_eq!(length, Some(expected.as_str()), "{headers:?}");
}

// An origin that is not an http(s) URL is said once at boot; nothing is
// forwarded, the page answers as without the variable.
#[test]
fn an_origin_that_is_not_a_url_is_reported_at_boot() {
    let root = plain_app("bad-origin");
    let server = Server::oj_dev_with(
        &root,
        &[
            ("OJ_ASSETS_ORIGIN", "p.example.test"),
            ("OJ_ASSETS_TOKEN", "sekret"),
        ],
    );
    let (status, body) = asset(&server);
    assert_ne!(status, 502, "{body}");
    assert!(!body.starts_with("UP:"), "{body}");
    let output = server.output();
    assert!(
        output.contains("the assets origin \"p.example.test\" is not an http(s) URL; uploaded assets are not forwarded"),
        "{output}"
    );
    assert!(!output.contains("sekret"), "{output}");
}

#[test]
fn a_start_app_forwards_the_route_too() {
    let Some(app) = start_app::app("assets-env") else {
        return;
    };
    let (up, _) = upstream();
    let server = Server::oj_dev_with(
        &app.0,
        &[
            ("OJ_ASSETS_ORIGIN", &format!("http://127.0.0.1:{up}")),
            ("OJ_ASSETS_TOKEN", "tok.en"),
        ],
    );
    assert_eq!(
        asset(&server),
        (
            200,
            "UP:/__l5e/assets-v1/abc/logo.webp?w=64&__lovable_token=tok.en;cookie=none".into()
        )
    );
    let (status, body) = server.request("GET", "/", &[]);
    assert_eq!(status, 200);
    assert!(body.contains("<html"), "{body}");
}
