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
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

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
    let flag = format!("--forward-console-log={}", log.display());
    let dev = Server::oj_dev_with_args(&app.0, &[flag.as_str()], &[]);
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

/// `OJ_FORWARD_CONSOLE_FILE` names the file for a bare `--forward-console-log`;
/// on its own it turns nothing on, and the flag's own path beats it.
#[tokio::test(flavor = "multi_thread")]
async fn the_forward_console_file_variable_names_the_file_only_under_the_flag() {
    let Some(app) = app("forward-console-env") else {
        return;
    };
    let from_env = app.0.join("logs/from-env.jsonl");
    let from_flag = app.0.join("logs/from-flag.jsonl");
    let env = [("OJ_FORWARD_CONSOLE_FILE", from_env.to_str().unwrap())];
    // Nothing inherited from the process running this test may turn
    // forwarding on by itself, or the flag would prove nothing.
    let inherited: Vec<&str> = oj_env::AGENT_ENV_VARS
        .iter()
        .copied()
        .chain([
            "CURSOR_EXTENSION_HOST_ROLE",
            "OJ_FORWARD_CONSOLE",
            "OJ_HMR_GATE",
            "LOVABLE_DEV_SERVER",
        ])
        .collect();
    // The variable alone: no file, and the client is not told to forward.
    {
        let dev = Server::oj_dev_without(&app.0, &[], &env, &inherited);
        assert!(!from_env.exists(), "the variable alone created the file");
        let (status, client) = dev.request("GET", "/@oj/client.js", &[]);
        assert_eq!(status, 200);
        assert!(
            client.contains("const forwardConsole = {\"enabled\":false"),
            "the variable alone turned forwarding on"
        );
    }
    // The bare flag: the variable's file, and forwarding on.
    {
        let dev = Server::oj_dev_without(&app.0, &["--forward-console-log"], &env, &inherited);
        assert_eq!(std::fs::read_to_string(&from_env).unwrap(), "");
        let (_, client) = dev.request("GET", "/@oj/client.js", &[]);
        assert!(
            client.contains("const forwardConsole = {\"enabled\":true"),
            "forwarding is on under the flag"
        );
    }
    // The flag's own file beats the variable's.
    let flag = format!("--forward-console-log={}", from_flag.display());
    let _dev = Server::oj_dev_with_args(&app.0, &[flag.as_str()], &env);
    assert_eq!(std::fs::read_to_string(&from_flag).unwrap(), "");
    std::fs::remove_file(&from_env).unwrap();
    let _again = Server::oj_dev_with_args(&app.0, &[flag.as_str()], &env);
    assert!(!from_env.exists(), "the variable's file was not touched");
}

/// A bare flag with no variable fails the boot, naming both ways to say the file.
#[test]
fn a_bare_forward_console_log_flag_without_the_variable_refuses_to_start() {
    let Some(app) = app("forward-console-bare") else {
        return;
    };
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_oj"))
        .args([
            "dev",
            app.0.to_str().unwrap(),
            "--forward-console-log",
            "--port",
            "0",
        ])
        .env_remove("OJ_FORWARD_CONSOLE_FILE")
        .current_dir(&app.0)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("OJ_FORWARD_CONSOLE_FILE"), "{stderr}");
    assert!(stderr.contains("--forward-console-log=<path>"), "{stderr}");
}

/// A client that offers the `oj-hmr` subprotocol on Start's page socket (a
/// readiness probe, a tool) is not a page: not counted, not waited for.
#[tokio::test(flavor = "multi_thread")]
async fn a_probe_on_starts_page_socket_is_not_a_viewer() {
    let Some(app) = app("viewer-bridge-probe") else {
        return;
    };
    let dev = Server::oj_dev_with_args(&app.0, &["--viewer-bridge"], &[]);
    let mut request = format!("ws://127.0.0.1:{}/@oj-start/hmr", dev.port)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "oj-hmr".parse().unwrap());
    let (_probe, response) = tokio_tungstenite::connect_async(request)
        .await
        .expect("the probe's socket opens");
    assert_eq!(
        response
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some("oj-hmr")
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(gate_status(&dev)["viewerCount"], 0, "{}", dev.output());
    let started = std::time::Instant::now();
    let (status, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"return 1","timeout_ms":4000}"#,
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 0, "{out}");
    assert!(started.elapsed() < Duration::from_secs(2), "not waited for");
}

/// Under the granular gate a held edit applies in place: the flush reloads
/// nothing, so a snippet sent at once runs in the same page without waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_snippet_after_a_granular_flush_runs_at_once_in_the_page_that_stayed() {
    let Some(app) = app("viewer-bridge-granular") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let root = app.0.clone();
    let dev = Server::oj_dev_with_args(
        &root,
        &["--viewer-bridge"],
        &[("OJ_HMR_GATE", "1"), ("OJ_HMR_FULL_RELOAD", "false")],
    );
    let page = open_mounted(&dev).await;
    viewers_at(&dev, 1).await;
    page.eval::<bool>("(window.__mark = 'stays', true)").await;
    let original = std::fs::read_to_string(root.join(WIDGET)).unwrap();
    let edited = original.replace("\"jsxglob:\"", "\"jsxgranular:\"");
    assert_ne!(edited, original, "the widget's text marker moved");
    std::fs::write(root.join(WIDGET), edited).unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = gate_status(&dev);
        if status["count"].as_u64().is_some_and(|n| n > 0) || status["heldReload"] == true {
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
    let started = std::time::Instant::now();
    let (status, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"return window.__mark ?? null","timeout_ms":5000}"#,
    );
    let took = started.elapsed();
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["responded_count"], 1, "{out}\n{}", dev.output());
    assert_eq!(
        out["results"][0]["value"], "stays",
        "the same page, not a reload: {out}"
    );
    assert!(
        took < Duration::from_secs(2),
        "answered at once, no wait for a reload: {took:?}"
    );
    page.close().await;
}

/// Two tabs on a Start app: two viewers, two answers under distinct ids,
/// each page's own value (answers key on the connection, not the page url).
#[tokio::test(flavor = "multi_thread")]
async fn two_start_pages_answer_each_for_itself() {
    let Some(app) = app("viewer-bridge-two") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev_with_args(&app.0, &["--viewer-bridge"], &[]);
    let first = open_mounted(&dev).await;
    let second = open_mounted(&dev).await;
    viewers_at(&dev, 2).await;
    first.eval::<bool>("(window.__who = 'first', true)").await;
    second.eval::<bool>("(window.__who = 'second', true)").await;
    let (status, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"return window.__who","timeout_ms":5000}"#,
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 2, "{out}");
    assert_eq!(out["responded_count"], 2, "{out}\n{}", dev.output());
    let results = out["results"].as_array().unwrap();
    let mut values: Vec<&str> = results
        .iter()
        .map(|r| r["value"].as_str().unwrap())
        .collect();
    values.sort();
    assert_eq!(values, ["first", "second"], "{out}");
    assert_ne!(results[0]["viewer_id"], results[1]["viewer_id"], "{out}");
    first.close().await;
    viewers_at(&dev, 1).await;
    second.close().await;
    viewers_at(&dev, 0).await;
}

/// `--forward-console-log <path>` (a space) names no file to the flag: the
/// path is read as the root, and with no variable the boot says so.
#[test]
fn a_path_after_a_space_is_not_the_flags_file() {
    let Some(app) = app("forward-console-space") else {
        return;
    };
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_oj"))
        .args([
            "dev",
            "--forward-console-log",
            app.0.join("logs/by-space.jsonl").to_str().unwrap(),
            "--port",
            "0",
        ])
        .env_remove("OJ_FORWARD_CONSOLE_FILE")
        .current_dir(&app.0)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("read as the root"), "{stderr}");
    assert!(
        !app.0.join("logs/by-space.jsonl").exists(),
        "no file was made for it"
    );
}

/// A document whose live-reload tag carries `data-oj-hmr="page"` (the one a
/// worker environment renders; here a harness page that writes the tag
/// itself): the dev client opens the page's socket and is its one viewer,
/// Start's client dials with `hmr=page` and is none, and a snippet answers
/// at once rather than at the timeout for a socket that runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_whose_tag_is_marked_is_one_viewer_on_the_dev_clients_socket() {
    let Some(app) = app("viewer-bridge-marked") else {
        return;
    };
    if browser::skip() {
        return;
    }
    std::fs::write(
        app.0.join("public/marked.html"),
        r#"<!doctype html><html><head>
<script type="module" src="/@vite/client"></script>
<script type="module" src="/@oj-start/live-reload.js?g=0" data-oj-hmr="page"></script>
</head><body><p id="marked">marked</p></body></html>
"#,
    )
    .unwrap();
    let dev = Server::oj_dev_with_args(&app.0, &["--viewer-bridge"], &[]);
    let sockets = r#"window.__sockets = [];
const OjWebSocket = window.WebSocket;
window.WebSocket = class extends OjWebSocket {
  constructor(url, protocols) {
    super(url, protocols);
    window.__sockets.push(String(url));
  }
};"#;
    let page = Page::open_with_script(&dev.url("/marked.html"), Some(sockets)).await;
    page.wait_for("window.__sockets.length >= 2", WAIT).await;
    viewers_at(&dev, 1).await;
    let urls: Vec<String> = page.eval("window.__sockets").await;
    assert!(
        urls.iter()
            .any(|u| u.contains("/@oj-start/hmr?") && u.contains("hmr=page")),
        "Start's client says the dev client holds the page: {urls:?}"
    );
    assert!(
        urls.iter().any(|u| !u.contains("/@oj-start/hmr")),
        "the dev client's own socket: {urls:?}"
    );
    let started = std::time::Instant::now();
    let (status, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"return document.getElementById('marked').textContent","timeout_ms":4000}"#,
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(out["responded_count"], 1, "{out}\n{}", dev.output());
    assert_eq!(out["timed_out_count"], 0, "{out}");
    assert_eq!(out["results"][0]["value"], "marked", "{out}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "answered at once, not at the timeout: {:?}",
        started.elapsed()
    );
    page.close().await;
    viewers_at(&dev, 0).await;
}

/// Vite: `hot.send` reaches the server's listeners and no page, the sender
/// included. On a Start page it travels Start's socket, which fans out nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_tabs_hot_send_reaches_no_tab_not_even_itself() {
    let Some(app) = app("viewer-bridge-fanout") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev_with_args(&app.0, &["--viewer-bridge"], &[]);
    let a = open_mounted(&dev).await;
    let b = open_mounted(&dev).await;
    viewers_at(&dev, 2).await;
    a.eval::<bool>("(window.__sender = true, true)").await;
    let (_, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"window.__heard = []; const m = await import('/@vite/client'); window.__hot = m.createHotContext('/probe.js'); window.__hot.on('app:x', (d) => window.__heard.push(d)); return true","timeout_ms":5000}"#,
    );
    assert_eq!(out["responded_count"], 2, "{out}");
    let (_, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"if (window.__sender) window.__hot.send('app:x', { from: 'a' }); return true","timeout_ms":5000}"#,
    );
    assert_eq!(out["responded_count"], 2, "{out}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (_, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"return window.__heard","timeout_ms":5000}"#,
    );
    assert_eq!(out["responded_count"], 2, "{out}");
    for r in out["results"].as_array().unwrap() {
        assert_eq!(
            r["value"],
            serde_json::json!([]),
            "a tab heard a tab: {out}"
        );
    }
    a.close().await;
    b.close().await;
}

/// Vite's `invalidate()` sends `vite:invalidate` and leaves the reload to the
/// server. On a Start page the dev client has no socket of its own: the frame
/// must take Start's, not reload the page.
#[tokio::test(flavor = "multi_thread")]
async fn a_dev_client_invalidate_on_a_start_page_does_not_reload_it() {
    let Some(app) = app("viewer-bridge-invalidate") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev_with_args(&app.0, &["--viewer-bridge"], &[]);
    let page = open_mounted(&dev).await;
    viewers_at(&dev, 1).await;
    page.eval::<bool>("(window.__mark = 'kept', true)").await;
    let (_, out) = post_json(
        &dev,
        "/__oj/execute",
        r#"{"code":"const m = await import('/@vite/client'); m.createHotContext('/probe.js').invalidate('from test'); return true","timeout_ms":5000}"#,
    );
    assert_eq!(out["responded_count"], 1, "{out}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        page.eval::<serde_json::Value>("window.__mark ?? null")
            .await,
        "kept",
        "the page reloaded:\n{}",
        dev.output()
    );
    page.close().await;
}
