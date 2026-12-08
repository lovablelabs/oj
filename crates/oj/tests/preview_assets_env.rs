// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The asset forward on a spawned `oj dev`, switched on by the environment
//! alone: `OJ_ASSETS_ORIGIN` and `OJ_ASSETS_TOKEN`, or the names a Lovable
//! sandbox sets (`LOVABLE_PREVIEW_HOST`, `LOVABLE_PREVIEW_TOKEN`), on a plain
//! app and on a TanStack Start app.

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
/// the request's `cookie` header value after `;cookie=`.
fn upstream() -> (u16, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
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
    (port, handle)
}

fn asset(server: &Server) -> (u16, String) {
    server.request(
        "GET",
        "/__l5e/assets-v1/abc/logo.webp?w=64",
        &[("cookie", "session=1".to_string())],
    )
}

#[test]
fn the_sandbox_s_names_switch_the_forward_on() {
    let (up, _upstream) = upstream();
    let root = plain_app("sandbox-names");
    let server = Server::oj_dev_with(
        &root,
        &[
            ("LOVABLE_PREVIEW_HOST", &format!("http://127.0.0.1:{up}")),
            ("LOVABLE_PREVIEW_TOKEN", "tok.en"),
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

#[test]
fn oj_s_own_names_win_over_the_sandbox_s() {
    let (up, _upstream) = upstream();
    let root = plain_app("own-names");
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

#[test]
fn a_start_app_forwards_the_route_too() {
    let Some(app) = start_app::app("assets-env") else {
        return;
    };
    let (up, _upstream) = upstream();
    let server = Server::oj_dev_with(
        &app.0,
        &[
            ("LOVABLE_PREVIEW_HOST", &format!("http://127.0.0.1:{up}")),
            ("LOVABLE_PREVIEW_TOKEN", "tok.en"),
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
