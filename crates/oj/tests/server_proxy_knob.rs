// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `OJ_SERVER_PROXY` on a spawned `oj dev`: the entries it names are served
//! ahead of the config's, and a value the built-in proxy could not serve
//! refuses the boot, naming the entry.

#[allow(dead_code)]
mod start_app;

use std::io::Read as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use start_app::Server;

/// A plain app with a `/api` proxy of its own; removed with its temp dir.
fn app(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("oj-server-proxy-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"server-proxy-app","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><html><head><title>t</title></head><body>hi</body></html>",
    )
    .unwrap();
    root
}

/// An upstream that answers `UP:<path>;key=<x-dev-key>`.
fn upstream() -> (u16, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = head.split_whitespace().nth(1).unwrap_or("?").to_string();
            let key = head
                .lines()
                .find_map(|l| l.strip_prefix("x-dev-key: "))
                .unwrap_or("none")
                .trim()
                .to_string();
            let body = format!("UP:{path};key={key}");
            let _ = std::io::Write::write_all(
                &mut stream,
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    (port, handle)
}

#[test]
fn the_launcher_s_entries_are_served_ahead_of_the_config_s() {
    let (up, _upstream) = upstream();
    let root = app("served");
    std::fs::write(
        root.join("vite.config.mjs"),
        format!(
            "export default {{ plugins: [], server: {{ proxy: {{ \"/api\": {{ target: \"http://127.0.0.1:{up}\", headers: {{ \"x-dev-key\": \"config\" }} }} }} }} }};\n"
        ),
    )
    .unwrap();
    let extra = format!(
        r#"{{"/api/assets/": {{"target": "http://127.0.0.1:{up}", "changeOrigin": true, "headers": {{"x-dev-key": "launcher"}}}}}}"#
    );
    let server = Server::oj_dev_with(&root, &[("OJ_SERVER_PROXY", &extra)]);
    let (status, body) = server.request("GET", "/api/assets/a.png", &[]);
    assert_eq!(
        (status, body.as_str()),
        (200, "UP:/api/assets/a.png;key=launcher")
    );
    let (status, body) = server.request("GET", "/api/x", &[]);
    assert_eq!((status, body.as_str()), (200, "UP:/api/x;key=config"));
    assert!(
        server.logs("proxy: /api/assets/, /api"),
        "the boot names the launcher's entries first: {}",
        server.output()
    );
}

#[test]
fn an_entry_the_built_in_proxy_cannot_serve_refuses_the_boot() {
    let root = app("refused");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("dev")
        .arg(&root)
        .args(["--port", &start_app::free_port().to_string()])
        .env(
            "OJ_SERVER_PROXY",
            r#"{"/api": {"target": "http://127.0.0.1:9", "hosted": ["configure"]}}"#,
        )
        .current_dir(&root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // A server that took the entry would run for good: it is given a
    // moment to refuse, then stopped, so the test fails instead of hanging.
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("oj dev started with an entry the built-in proxy cannot serve");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!status.success(), "{stderr}");
    assert!(
        stderr.contains("OJ_SERVER_PROXY: entry \"/api\": an option only the plugin host applies"),
        "{stderr}"
    );
}

// A TanStack Start app routes by the same table: a launcher's entry takes
// its urls ahead of the app's own handler and the SSR page.
#[test]
fn a_start_app_serves_the_launcher_s_entries_too() {
    let Some(app) = start_app::app("server-proxy-knob") else {
        return;
    };
    let (up, _upstream) = upstream();
    let extra = format!(
        r#"{{"/uploads/": {{"target": "http://127.0.0.1:{up}", "changeOrigin": true, "headers": {{"x-dev-key": "launcher"}}}}}}"#
    );
    let server = Server::oj_dev_with(&app.0, &[("OJ_SERVER_PROXY", &extra)]);
    let (status, body) = server.request("GET", "/uploads/a.png?w=1", &[]);
    assert_eq!(
        (status, body.as_str()),
        (200, "UP:/uploads/a.png?w=1;key=launcher")
    );
    // The page is still the app's.
    let (status, body) = server.request("GET", "/", &[]);
    assert_eq!(status, 200);
    assert!(body.contains("<html"), "{body}");
}
