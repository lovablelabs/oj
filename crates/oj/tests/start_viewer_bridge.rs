// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj dev --viewer-bridge` and `--forward-console-log` on a TanStack Start
//! app, where Start's own client holds the page's socket: the page counts
//! as a viewer, a snippet runs in it and answers through that socket, its
//! console reaches the log, and a snippet sent while the gate's flush
//! reloads the page waits for the page that comes back.
//! The tests skip without Chrome or the start-app fixture.

#[path = "../../oj_server/tests/dev/browser.rs"]
#[allow(dead_code)]
mod browser;
#[allow(dead_code)]
mod start_app;

use std::io::{Read, Write};
use std::time::Duration;

use browser::Page;
use start_app::{app, Server, WAIT};

const MOUNTED: &str = "document.querySelector('[data-testid=\"client-mounted\"]')?.textContent.trim() === 'client-mounted-ok'";
const WIDGET: &str = "src/widgets/glob-widget.jsx";

/// `POST <path>` with a JSON body, over a plain connection from this machine.
fn post_json(dev: &Server, path: &str, body: &str) -> (u16, serde_json::Value) {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", dev.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        dev.port,
        body.len()
    )
    .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw);
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {text}"));
    let (_, body) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
    (
        status,
        serde_json::from_str(body).unwrap_or(serde_json::Value::String(body.to_string())),
    )
}

fn gate_status(dev: &Server) -> serde_json::Value {
    let (status, body) = dev.request("GET", "/__hmr_gate", &[]);
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

async fn viewers_at(dev: &Server, count: u64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = gate_status(dev);
        if status["viewerCount"] == count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "viewerCount never reached {count}: {status}\n{}",
            dev.output()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn open_mounted(dev: &Server) -> Page {
    let page = Page::open(&dev.url("/")).await;
    page.wait_for(MOUNTED, WAIT).await;
    page
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_page_is_a_viewer_and_runs_the_snippet_through_starts_socket() {
    let Some(app) = app("viewer-bridge") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev_with_args(&app.0, &["--viewer-bridge"], &[]);
    assert_eq!(gate_status(&dev)["viewerCount"], 0);
    let page = open_mounted(&dev).await;
    viewers_at(&dev, 1).await;
    page.eval::<bool>("(window.__mark = 'kept', true)").await;
    let (status, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"return { mark: window.__mark, mounted: !!document.querySelector('[data-testid=\"client-mounted\"]') }","timeout_ms":5000}"#,
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(out["responded_count"], 1, "{out}\n{}", dev.output());
    assert_eq!(
        out["results"][0]["value"],
        serde_json::json!({ "mark": "kept", "mounted": true }),
        "{out}"
    );
    let (_, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"throw new RangeError('start-nope')","timeout_ms":5000}"#,
    );
    assert_eq!(out["results"][0]["ok"], false, "{out}");
    assert_eq!(out["results"][0]["error"]["name"], "RangeError", "{out}");
    assert_eq!(out["results"][0]["error"]["message"], "start-nope", "{out}");
    page.close().await;
    viewers_at(&dev, 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_flag_a_start_server_has_no_execute() {
    let Some(app) = app("viewer-bridge-off") else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = post_json(&dev, "/__oj/execute", r#"{"code":"return 1"}"#);
    assert_eq!(status, 404);
    assert!(gate_status(&dev).get("viewerCount").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_pages_console_reaches_the_forward_console_log() {
    let Some(app) = app("forward-console-log") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let log = app.0.join("logs/forward-console.jsonl");
    let dev = Server::oj_dev_with_args(
        &app.0,
        &["--forward-console-log", log.to_str().unwrap()],
        &[],
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "");
    let page = open_mounted(&dev).await;
    page.eval::<bool>("(console.error('boom-start-console'), true)")
        .await;
    page.eval::<bool>("(setTimeout(() => { throw new Error('boom-start-throw'); }), true)")
        .await;
    let deadline = tokio::time::Instant::now() + WAIT;
    let lines = loop {
        let text = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        if lines.iter().any(|l| l["type"] == "log") && lines.iter().any(|l| l["type"] == "error") {
            break lines;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the log never got both lines:\n{text}\n{}",
            dev.output()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let logged = lines.iter().find(|l| l["type"] == "log").unwrap();
    assert_eq!(logged["data"]["level"], "error", "{logged}");
    assert_eq!(logged["data"]["message"], "boom-start-console", "{logged}");
    let thrown = lines.iter().find(|l| l["type"] == "error").unwrap();
    assert_eq!(thrown["data"]["message"], "boom-start-throw", "{thrown}");
    assert!(thrown["receivedAt"].is_u64());
    page.close().await;
}

/// The flow the bridge exists for: an edit held by the gate, the gate's
/// flush reloading the page, and a snippet sent at once, which must run in
/// the reloaded page rather than the one going away.
#[tokio::test(flavor = "multi_thread")]
async fn a_snippet_sent_as_the_gates_flush_reloads_the_page_runs_in_the_reloaded_page() {
    let Some(app) = app("viewer-bridge-flush") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let root = app.0.clone();
    let dev = Server::oj_dev_with_args(&root, &["--viewer-bridge"], &[("OJ_HMR_GATE", "1")]);
    let page = open_mounted(&dev).await;
    viewers_at(&dev, 1).await;
    page.eval::<bool>("(window.__mark = 'before', true)").await;
    // An edit the full-reload gate holds.
    let original = std::fs::read_to_string(root.join(WIDGET)).unwrap();
    let edited = original.replace("\"jsxglob:\"", "\"jsxflushed:\"");
    assert_ne!(edited, original, "the widget's text marker moved");
    std::fs::write(root.join(WIDGET), edited).unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = gate_status(&dev);
        if status["heldReload"] == true || status["count"].as_u64().is_some_and(|n| n > 0) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the gate never held the edit: {status}\n{}",
            dev.output()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, body) = dev.request("POST", "/__hmr_flush", &[]);
    assert_eq!(status, 200, "flush: {body}");
    // At once: the page is being told to reload as this goes out.
    let (status, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"return { mark: window.__mark ?? null, text: document.querySelector('[data-testid=\"glob-jsx\"]')?.textContent ?? '' }","timeout_ms":5000}"#,
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 1, "{out}\n{}", dev.output());
    assert_eq!(out["responded_count"], 1, "{out}\n{}", dev.output());
    let value = &out["results"][0]["value"];
    assert_eq!(
        value["mark"],
        serde_json::Value::Null,
        "the reloaded page, not the old one: {out}"
    );
    assert!(
        value["text"].as_str().unwrap().contains("jsxflushed:"),
        "the reloaded page shows the edit: {out}"
    );
    page.close().await;
}
