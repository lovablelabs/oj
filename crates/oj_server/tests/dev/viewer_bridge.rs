// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj dev --viewer-bridge`: `/__oj/execute` runs a snippet in each page
//! running the dev client, over that client's socket, waiting first for a
//! page the server told to reload to be back; the gate status says how many
//! pages there are. Off, execute is 404; on, a browser's or a proxied
//! request is refused, and only a connection from this machine may execute.
//! The browser cases skip without Chrome.

use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use futures_util::SinkExt;
use tokio_tungstenite::tungstenite::Message;

use crate::listen::{frame_matching, Ws, WAIT};
use crate::{App, Server, INDEX_HTML};

fn files() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "package.json",
            r#"{"name":"viewer-bridge-app","version":"1.0.0"}"#,
        ),
        (
            "src/main.js",
            "document.title = \"bridged\";\nwindow.__READY = true;\n",
        ),
        ("index.html", INDEX_HTML),
    ]
}

async fn bridged(app: &App) -> Server {
    let mut dev = app.dev();
    dev.viewer_bridge = true;
    crate::serve(dev).await
}

/// `GET /__hmr_gate` through the router: the status that carries `viewerCount`.
async fn gate_status(server: &Server) -> serde_json::Value {
    let res = server.get("/__hmr_gate").await;
    assert_eq!(res.status, 200, "{}", res.body);
    serde_json::from_str(&res.body).unwrap()
}

/// `POST /__oj/execute` through the router (no connection: a local caller).
async fn execute_with(server: &Server, body: &str, headers: &[(&str, &str)]) -> crate::Response {
    let mut req = Request::post("/__oj/execute").header("content-type", "application/json");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    server
        .request(req.body(Body::from(body.to_string())).unwrap())
        .await
}

/// Waits until the gate status counts `count` pages (the socket's upgrade
/// callback counts a page a moment after the handshake).
async fn viewers_at(server: &Server, count: u64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = gate_status(server).await;
        if status["viewerCount"] == count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "viewerCount never reached {count}: {status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `POST /__oj/execute` over TCP, as a tool on this machine sends it.
async fn execute_over_tcp(addr: SocketAddr, body: serde_json::Value) -> (u16, serde_json::Value) {
    let res = reqwest::Client::new()
        .post(format!("http://{addr}/__oj/execute"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("execute answered");
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)),
    )
}

fn is_execute(frame: &serde_json::Value) -> bool {
    frame["type"] == "custom" && frame["event"] == "oj:execute"
}

/// A fake page: answers the next execute frame on `page` with `reply(request_id)`.
async fn page_answers(
    page: &mut Ws,
    reply: impl FnOnce(&str) -> serde_json::Value,
) -> serde_json::Value {
    let frame = frame_matching(page, "the execute frame", is_execute).await;
    let request_id = frame["data"]["request_id"].as_str().unwrap().to_string();
    let data = reply(&request_id);
    let answer =
        serde_json::json!({ "type": "custom", "event": "oj:execute-result", "data": data });
    page.send(Message::Text(answer.to_string().into()))
        .await
        .unwrap();
    frame
}

fn ok_value(value: serde_json::Value) -> impl FnOnce(&str) -> serde_json::Value {
    move |id| serde_json::json!({ "request_id": id, "ok": true, "value": value, "duration_ms": 1 })
}

#[tokio::test(flavor = "multi_thread")]
async fn off_by_default_execute_is_not_found_and_the_gate_says_no_count() {
    let app = App::new(&files());
    let server = app.serve().await;
    assert_eq!(
        execute_with(&server, r#"{"code":"return 1"}"#, &[])
            .await
            .status,
        404
    );
    assert!(gate_status(&server).await.get("viewerCount").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gate_status_counts_pages_running_the_dev_client() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    assert_eq!(gate_status(&server).await["viewerCount"], 0);
    let listening = server.listen().await;
    // A tool on Vite's channel (the editor beside the page) is not a viewer.
    let (_tool, _) = server.ws(listening.addr, "/", Some("vite-hmr")).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(gate_status(&server).await["viewerCount"], 0);
    let (first, _) = server.ws(listening.addr, "/__ws", None).await;
    let (_second, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 2).await;
    drop(first);
    viewers_at(&server, 1).await;
    // With the gate itself on, the count joins its status.
    let gated = App::new(&files());
    gated.write(&[("oj.config.json", r#"{"server":{"hmrGate":true}}"#)]);
    let server = bridged(&gated).await;
    let status = gate_status(&server).await;
    assert_eq!(status["enabled"], true, "{status}");
    assert_eq!(status["viewerCount"], 0, "{status}");
    assert!(status["startedAt"].is_number(), "{status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browsers_a_proxied_or_a_relayed_request_is_refused() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    for headers in [
        &[("origin", "http://localhost:5199")][..],
        &[("x-forwarded-host", "preview.example")][..],
        &[("x-forwarded-for", "203.0.113.9")][..],
        &[("sec-fetch-site", "same-origin")][..],
        &[("via", "1.1 relay")][..],
    ] {
        assert_eq!(
            execute_with(&server, r#"{"code":"return 1"}"#, headers)
                .await
                .status,
            403,
            "{headers:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_execute_body_is_refused_before_any_page_hears_of_it() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    for (body, status, error) in [
        ("{not json", 400, "invalid_json"),
        ("[]", 400, "body must be a JSON object"),
        (r#"{"code":""}"#, 400, "code must be a non-empty string"),
    ] {
        let res = execute_with(&server, body, &[]).await;
        assert_eq!(res.status, status, "{body}: {}", res.body);
        let parsed: serde_json::Value = serde_json::from_str(&res.body).unwrap();
        assert_eq!(parsed["error"], error, "{body}");
    }
    let huge = format!(r#"{{"code":"{}"}}"#, "x".repeat(70 * 1024));
    let res = execute_with(&server, &huge, &[]).await;
    assert_eq!(res.status, 413, "{}", res.body);
    // Nothing reached the page: the next frame it gets is a real execute.
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 7", "timeout_ms": 4000 }),
    ));
    let frame = page_answers(&mut page, ok_value(7.into())).await;
    assert_eq!(frame["data"]["code"], "return 7");
    let (status, out) = post.await.unwrap();
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["results"][0]["value"], 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_reaches_every_page_and_answers_with_each_result() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut first, _) = server.ws(listening.addr, "/__ws", None).await;
    let (mut second, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 2).await;
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return document.title", "timeout_ms": 4000 }),
    ));
    let started = tokio::time::Instant::now();
    let frame = page_answers(&mut first, ok_value("one".into())).await;
    assert_eq!(frame["data"]["code"], "return document.title");
    page_answers(&mut second, |id| {
        serde_json::json!({
            "request_id": id, "ok": false, "duration_ms": 5,
            "error": { "name": "TypeError", "message": "no title", "stack": "TypeError: no title" },
        })
    })
    .await;
    let (status, out) = post.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "answered before the timeout"
    );
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 2);
    assert_eq!(out["responded_count"], 2);
    assert_eq!(out["timed_out_count"], 0);
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    let ok = results.iter().find(|r| r["ok"] == true).unwrap();
    assert_eq!(ok["value"], "one");
    let failed = results.iter().find(|r| r["ok"] == false).unwrap();
    assert_eq!(failed["error"]["message"], "no title");
    assert_ne!(ok["viewer_id"], failed["viewer_id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_never_answers_is_counted_out_at_the_timeout() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut answers, _) = server.ws(listening.addr, "/__ws", None).await;
    let (mut silent, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 2).await;
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 400 }),
    ));
    page_answers(&mut answers, ok_value(1.into())).await;
    // The silent page got the frame too, and says nothing.
    frame_matching(&mut silent, "the execute frame", is_execute).await;
    let (status, out) = post.await.unwrap();
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 2);
    assert_eq!(out["responded_count"], 1);
    assert_eq!(out["timed_out_count"], 1);
    assert_eq!(out["results"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_page_open_execute_answers_at_once() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let started = tokio::time::Instant::now();
    let res = execute_with(&server, r#"{"code":"return 1","timeout_ms":5000}"#, &[]).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(res.status, 200, "{}", res.body);
    let out: serde_json::Value = serde_json::from_str(&res.body).unwrap();
    assert_eq!(out["viewer_count"], 0);
    assert_eq!(out["results"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_on_vites_channel_hears_the_frame_but_is_not_waited_for() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut tool, _) = server.ws(listening.addr, "/", Some("vite-hmr")).await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 4000 }),
    ));
    page_answers(&mut page, ok_value(1.into())).await;
    let (_, out) = post.await.unwrap();
    assert_eq!(out["viewer_count"], 1);
    assert_eq!(out["timed_out_count"], 0);
    // The broadcast is one channel: the tool saw the frame go by.
    frame_matching(
        &mut tool,
        "the execute frame on the tool's socket",
        is_execute,
    )
    .await;
}

/// The reload case the bridge exists for: the server told the page to reload
/// (here by the frame itself; the gate's flush and a document edit send the
/// same), so a snippet sent before it is back waits for the page that comes
/// back, and asks that one.
#[tokio::test(flavor = "multi_thread")]
async fn a_snippet_on_the_heels_of_a_reload_waits_for_the_page_to_come_back() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    server
        .built
        .reload_tx
        .send(r#"{"type":"full-reload","reason":"test","path":"*"}"#.into())
        .unwrap();
    frame_matching(&mut page, "the reload frame", |f| {
        f["type"] == "full-reload"
    })
    .await;
    // The page is unloading: its socket closes a moment later, and the new
    // document connects after that.
    let addr = listening.addr;
    let post = tokio::spawn(execute_over_tcp(
        addr,
        serde_json::json!({ "code": "return 'after'", "timeout_ms": 4000 }),
    ));
    tokio::time::sleep(Duration::from_millis(150)).await;
    drop(page);
    viewers_at(&server, 0).await;
    let (mut back, _) = server.ws(addr, "/__ws", None).await;
    let started = tokio::time::Instant::now();
    page_answers(&mut back, ok_value("after".into())).await;
    let (status, out) = post.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(status, 200, "{out}");
    assert_eq!(
        out["viewer_count"], 1,
        "the page that came back, not the one that left: {out}"
    );
    assert_eq!(out["responded_count"], 1);
    assert_eq!(out["results"][0]["value"], "after");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reloading_page_that_never_returns_is_waited_for_only_the_timeout() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    server
        .built
        .reload_tx
        .send(r#"{"type":"full-reload","reason":"test","path":"*"}"#.into())
        .unwrap();
    frame_matching(&mut page, "the reload frame", |f| {
        f["type"] == "full-reload"
    })
    .await;
    drop(page);
    viewers_at(&server, 0).await;
    let started = tokio::time::Instant::now();
    let (status, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 300 }),
    )
    .await;
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(300),
        "waited for the page: {took:?}"
    );
    assert!(took < Duration::from_secs(2), "{took:?}");
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 0);
}

/// The real dev client: a snippet's value, a throw, `undefined`, and a value
/// structuredClone cannot take.
#[tokio::test(flavor = "multi_thread")]
async fn the_dev_client_runs_the_snippet_and_reports_value_or_error() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let (status, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return { title: document.title, n: 1 + 1 }", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["responded_count"], 1, "{out}");
    assert_eq!(out["results"][0]["ok"], true, "{out}");
    assert_eq!(
        out["results"][0]["value"],
        serde_json::json!({ "title": "bridged", "n": 2 })
    );
    assert!(out["results"][0]["duration_ms"].is_number());
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "throw new TypeError('nope')", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(out["results"][0]["ok"], false, "{out}");
    assert_eq!(out["results"][0]["error"]["name"], "TypeError");
    assert_eq!(out["results"][0]["error"]["message"], "nope");
    assert!(out["results"][0]["error"]["stack"]
        .as_str()
        .unwrap()
        .contains("nope"));
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "await new Promise(r => setTimeout(r, 10));", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(out["results"][0]["ok"], true, "{out}");
    assert_eq!(
        out["results"][0]["value"],
        serde_json::json!({ "type": "undefined" })
    );
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return { f() {}, kept: 'yes' }", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(
        out["results"][0]["value"],
        serde_json::json!({ "kept": "yes" }),
        "{out}"
    );
    // What JSON cannot carry as is: a cycle, a BigInt, a returned Error.
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "const a = { n: 1n }; a.self = a; return a", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(out["results"][0]["ok"], true, "{out}");
    assert_eq!(
        out["results"][0]["value"],
        serde_json::json!({ "n": "1", "self": "[Circular]" }),
        "{out}"
    );
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return new RangeError('returned')", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(out["results"][0]["value"]["name"], "RangeError", "{out}");
    assert_eq!(out["results"][0]["value"]["message"], "returned", "{out}");
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}

/// The real dev client across a real reload: an edit to the document sends
/// a full-reload, the page reloads itself, and a snippet sent meanwhile runs
/// in the reloaded page.
#[tokio::test(flavor = "multi_thread")]
async fn the_dev_client_reloaded_by_an_edit_still_answers_the_snippet() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let bridge = server
        .built
        .viewer_bridge
        .clone()
        .expect("the bridge is on");
    let (_, before) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return (window.__mark = 'old')", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(before["results"][0]["value"], "old", "{before}");
    // The server's own full-reload, as a document edit or a gate flush sends it.
    server
        .built
        .reload_tx
        .send(r#"{"type":"full-reload","reason":"test","path":"*"}"#.into())
        .unwrap();
    // The socket task marks the page as it forwards the frame; the snippet
    // goes once that has happened, as a tool's does after a flush.
    let marked = tokio::time::Instant::now() + WAIT;
    while bridge.reloading_count() == 0 {
        assert!(
            tokio::time::Instant::now() < marked,
            "the page was never marked"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return { mark: window.__mark ?? null, title: document.title }", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(
        out["responded_count"], 1,
        "the reloaded page answered: {out}"
    );
    assert_ne!(
        out["results"][0]["viewer_id"], before["results"][0]["viewer_id"],
        "a new connection, not the old page: {out}"
    );
    assert_eq!(
        out["results"][0]["value"],
        serde_json::json!({ "mark": null, "title": "bridged" }),
        "the reloaded document, its mark gone: {out}"
    );
    page.close().await;
}

/// The flow a tool runs: an edit the gate holds, the gate's flush, and the
/// snippet at once, before the reload frame has even reached the page. The
/// flush itself marks the pages, so the snippet waits for the one that comes
/// back and runs there.
#[tokio::test(flavor = "multi_thread")]
async fn a_snippet_right_after_the_gates_flush_runs_in_the_page_that_comes_back() {
    let app = App::new(&files());
    app.write(&[("oj.config.json", r#"{"server":{"hmrGate":true}}"#)]);
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    // An edit the full-reload gate holds.
    server.text("/src/main.js").await;
    app.write(&[(
        "src/main.js",
        "document.title = \"edited\";\nwindow.__READY = true;\n",
    )]);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = gate_status(&server).await;
        if status["count"].as_u64().is_some_and(|n| n > 0) || status["heldReload"] == true {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the gate never held the edit: {status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let flushed = server
        .request(Request::post("/__hmr_flush").body(Body::empty()).unwrap())
        .await;
    assert_eq!(flushed.status, 200, "{}", flushed.body);
    let flushed: serde_json::Value = serde_json::from_str(&flushed.body).unwrap();
    assert_eq!(flushed["reload"], true, "{flushed}");
    // At once, as the tool does.
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return document.title", "timeout_ms": 4000 }),
    ));
    // The old page: it gets the reload, and must not be the one asked.
    frame_matching(&mut page, "the reload frame", |f| {
        f["type"] == "full-reload"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(page);
    viewers_at(&server, 0).await;
    let (mut back, _) = server.ws(listening.addr, "/__ws", None).await;
    let frame = page_answers(&mut back, ok_value("edited".into())).await;
    assert_eq!(frame["data"]["code"], "return document.title");
    let (status, out) = post.await.unwrap();
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(out["responded_count"], 1, "{out}");
    assert_eq!(out["results"][0]["value"], "edited");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_count_is_withheld_from_a_cross_origin_page_or_a_proxy() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    for headers in [
        &[("origin", "http://localhost:5199")][..],
        &[("x-forwarded-host", "preview.example")][..],
    ] {
        let mut req = Request::get("/__hmr_gate");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let res = server.request(req.body(Body::empty()).unwrap()).await;
        assert_eq!(res.status, 200, "{headers:?}");
        let status: serde_json::Value = serde_json::from_str(&res.body).unwrap();
        assert!(status.get("viewerCount").is_none(), "{headers:?}: {status}");
    }
    assert_eq!(gate_status(&server).await["viewerCount"], 0);
}

/// A worker running the dev client (it dials with `scope=worker`) has no
/// document: it is not a viewer, and a snippet is not waited for from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_running_the_dev_client_is_not_a_viewer() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (_worker, _) = server.ws(listening.addr, "/__ws?scope=worker", None).await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(gate_status(&server).await["viewerCount"], 1);
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 4000 }),
    ));
    page_answers(&mut page, ok_value(1.into())).await;
    let (_, out) = post.await.unwrap();
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(out["timed_out_count"], 0, "{out}");
}

/// A page (or a worker running the dev client) that sends the `oj:execute`
/// event itself runs nothing in the other pages: the frame is the bridge's
/// to send, and a client's copy is dropped, not re-broadcast.
#[tokio::test(flavor = "multi_thread")]
async fn a_pages_own_execute_frame_reaches_no_other_page() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut sender, _) = server.ws(listening.addr, "/__ws", None).await;
    let (mut other, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 2).await;
    let forged = serde_json::json!({
        "type": "custom",
        "event": "oj:execute",
        "data": { "request_id": "forged", "code": "document.title = 'owned'" },
    });
    sender
        .send(Message::Text(forged.to_string().into()))
        .await
        .unwrap();
    // A frame the pages do see, sent after: the first execute frame the
    // other page hears is this one, the forged one never arrived.
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 500 }),
    ));
    let first = frame_matching(&mut other, "the first execute frame", is_execute).await;
    assert_ne!(first["data"]["request_id"], "forged", "{first}");
    let (_, out) = post.await.unwrap();
    assert_eq!(out["viewer_count"], 2, "{out}");
}

/// The route takes POST alone, and a body over the cap is refused by its
/// size before it is read as a request: no page hears of it.
#[tokio::test(flavor = "multi_thread")]
async fn execute_takes_post_only_and_refuses_an_oversized_body_unread() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    assert_eq!(server.get("/__oj/execute").await.status, 405);
    let body = format!(r#"{{"code":"{}"}}"#, "a".repeat(70 * 1024));
    let res = execute_with(&server, &body, &[]).await;
    assert_eq!(res.status, 413, "{}", res.body);
}

/// A returned value whose graph shares references without cycles (a React
/// fiber tree's alternates, reachable from any DOM node of a React app): the
/// answer stays bounded, the page stays, and the socket with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_sharing_references_answers_bounded_and_keeps_the_page() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let (_, before) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 5000 }),
    )
    .await;
    let viewer = before["results"][0]["viewer_id"].clone();
    let code = r#"
        const make = (d, parent) => { const n = { d, parent, child: null, alternate: null }; if (d < 18) n.child = make(d + 1, n); return n; };
        const a = make(0, null), b = make(0, null);
        const link = (x, y) => { x.alternate = y; y.alternate = x; if (x.child) link(x.child, y.child); };
        link(a, b);
        return a;
    "#;
    let started = tokio::time::Instant::now();
    let (status, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": code, "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["responded_count"], 1, "the page answered: {out}");
    assert_eq!(out["left_count"], 0, "the page did not reload: {out}");
    assert!(
        out["results"][0].to_string().len() < 1024 * 1024,
        "a bounded answer, not {} bytes",
        out["results"][0].to_string().len()
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    // The same page, on the same socket.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, after) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 2", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(
        after["results"][0]["viewer_id"], viewer,
        "no reload: {after}"
    );
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}

/// What the runner makes of the other ways a snippet ends: a promise it
/// returns rejected, a thrown non-Error, `null` (not the undefined marker),
/// and one that never settles, which costs only its timeout and leaves the
/// page answering the next one.
#[tokio::test(flavor = "multi_thread")]
async fn the_dev_client_reports_a_rejection_a_plain_throw_null_and_outlives_a_hang() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let run = |code: &str, timeout: u64| {
        execute_over_tcp(
            listening.addr,
            serde_json::json!({ "code": code, "timeout_ms": timeout }),
        )
    };
    let (_, out) = run("return Promise.reject(new Error('later'))", 5000).await;
    assert_eq!(out["results"][0]["ok"], false, "{out}");
    assert_eq!(out["results"][0]["error"]["message"], "later", "{out}");
    let (_, out) = run("throw 'plain'", 5000).await;
    assert_eq!(out["results"][0]["ok"], false, "{out}");
    assert_eq!(out["results"][0]["error"]["message"], "plain", "{out}");
    assert!(
        out["results"][0]["error"]
            .get("name")
            .is_none_or(|n| n.is_null()),
        "{out}"
    );
    let (_, out) = run("return null", 5000).await;
    assert_eq!(out["results"][0]["ok"], true, "{out}");
    assert_eq!(out["results"][0]["value"], serde_json::Value::Null, "{out}");
    let started = tokio::time::Instant::now();
    let (_, out) = run("await new Promise(() => {}); return 'never'", 500).await;
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(out["responded_count"], 0, "{out}");
    assert_eq!(out["timed_out_count"], 1, "{out}");
    // The hung snippet holds nothing: the next one answers.
    let (_, out) = run("return 'after-hang'", 5000).await;
    assert_eq!(out["results"][0]["value"], "after-hang", "{out}");
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}

/// A request's frame reaching the page twice (a backlog drained beside a live
/// delivery) runs the snippet once: `executeHandled` keys on the request id.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_frame_delivered_twice_runs_once() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let frame = serde_json::json!({
        "type": "custom", "event": "oj:execute",
        "data": { "request_id": "exec-twice", "code": "window.__n = (window.__n || 0) + 1; return window.__n" },
    })
    .to_string();
    server.built.reload_tx.send(frame.clone()).unwrap();
    server.built.reload_tx.send(frame).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return window.__n", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(out["results"][0]["value"], 1, "ran once: {out}");
    page.close().await;
}

/// The counts a tool adds up: every page asked is answered, gone, or silent,
/// and the three sum to `viewer_count`; the envelope carries exactly the
/// keys a tool parses, each with its type.
#[tokio::test(flavor = "multi_thread")]
async fn the_counts_sum_to_the_pages_asked_and_the_envelope_has_only_the_keys_a_tool_reads() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut answers, _) = server.ws(listening.addr, "/__ws", None).await;
    let (mut leaves, _) = server.ws(listening.addr, "/__ws", None).await;
    let (mut silent, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 3).await;
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 600 }),
    ));
    page_answers(&mut answers, ok_value(1.into())).await;
    frame_matching(&mut leaves, "the execute frame", is_execute).await;
    leaves.close(None).await.unwrap();
    frame_matching(&mut silent, "the execute frame", is_execute).await;
    let (status, out) = post.await.unwrap();
    assert_eq!(status, 200, "{out}");
    let mut keys: Vec<&str> = out
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "left_count",
            "request_id",
            "responded_count",
            "results",
            "timed_out_count",
            "viewer_count"
        ],
        "{out}"
    );
    assert!(!out["request_id"].as_str().unwrap().is_empty(), "{out}");
    assert_eq!(out["viewer_count"], 3, "{out}");
    assert_eq!(out["responded_count"], 1, "{out}");
    assert_eq!(out["left_count"], 1, "{out}");
    assert_eq!(out["timed_out_count"], 1, "{out}");
    let result = &out["results"][0];
    assert!(result["viewer_id"].is_string(), "{out}");
    assert!(result["duration_ms"].is_number(), "{out}");
    assert_eq!(result["ok"], true, "{out}");
}

/// The timeout unsaid is 1500 ms: a silent page is waited for that long, not
/// the maximum, and a `timeout_ms` that is no number is the same.
#[tokio::test(flavor = "multi_thread")]
async fn the_timeout_unsaid_is_fifteen_hundred_milliseconds() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut silent, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    for body in [
        serde_json::json!({ "code": "return 1" }),
        serde_json::json!({ "code": "return 1", "timeout_ms": "soon" }),
    ] {
        let started = tokio::time::Instant::now();
        let post = tokio::spawn(execute_over_tcp(listening.addr, body));
        frame_matching(&mut silent, "the execute frame", is_execute).await;
        let (_, out) = post.await.unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(1500), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(3500), "{elapsed:?}");
        assert_eq!(out["timed_out_count"], 1, "{out}");
    }
}

/// Two executes in flight at once are two requests: each page answers each
/// under its own id, and each tool gets its own answer.
#[tokio::test(flavor = "multi_thread")]
async fn two_executes_in_flight_keep_their_answers_apart() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    let first = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 'first'", "timeout_ms": 4000 }),
    ));
    let second = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 'second'", "timeout_ms": 4000 }),
    ));
    // Answered with the code each frame carried, whichever arrives first.
    let mut ids = Vec::new();
    for _ in 0..2 {
        let frame = frame_matching(&mut page, "an execute frame", is_execute).await;
        let id = frame["data"]["request_id"].as_str().unwrap().to_string();
        let value = frame["data"]["code"]
            .as_str()
            .unwrap()
            .trim_start_matches("return ")
            .trim_matches('\'')
            .to_string();
        ids.push(id.clone());
        let answer = serde_json::json!({ "type": "custom", "event": "oj:execute-result",
            "data": { "request_id": id, "ok": true, "value": value, "duration_ms": 1 } });
        page.send(Message::Text(answer.to_string().into()))
            .await
            .unwrap();
    }
    assert_ne!(ids[0], ids[1]);
    let (_, first) = first.await.unwrap();
    let (_, second) = second.await.unwrap();
    assert_eq!(first["results"][0]["value"], "first", "{first}");
    assert_eq!(second["results"][0]["value"], "second", "{second}");
    assert_ne!(first["request_id"], second["request_id"]);
}

/// A result from a socket that was not asked (a tool on Vite's channel
/// echoing the frame) is nobody's answer: only the pages asked count.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_from_a_socket_that_was_not_asked_is_dropped() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (mut tool, _) = server.ws(listening.addr, "/", Some("vite-hmr")).await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    let post = tokio::spawn(execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return 1", "timeout_ms": 600 }),
    ));
    // The tool answers first, with the real id, claiming a value.
    let frame = frame_matching(&mut tool, "the execute frame", is_execute).await;
    let id = frame["data"]["request_id"].as_str().unwrap();
    let forged = serde_json::json!({ "type": "custom", "event": "oj:execute-result",
        "data": { "request_id": id, "ok": true, "value": "forged", "duration_ms": 1 } });
    tool.send(Message::Text(forged.to_string().into()))
        .await
        .unwrap();
    page_answers(&mut page, ok_value("real".into())).await;
    let (_, out) = post.await.unwrap();
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(out["responded_count"], 1, "{out}");
    assert_eq!(out["results"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(out["results"][0]["value"], "real", "{out}");
}

/// A snippet that reloads the page and never settles: the page is a viewer
/// that left, not one that timed out, and the answer comes when it leaves,
/// not at the timeout. The page that comes back answers the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_snippet_that_reloads_the_page_counts_it_as_left_not_timed_out() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let started = tokio::time::Instant::now();
    let (status, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "location.reload(); await new Promise(() => {})", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "answered as the page left"
    );
    assert_eq!(out["viewer_count"], 1, "{out}");
    assert_eq!(out["responded_count"], 0, "{out}");
    assert_eq!(out["left_count"], 1, "{out}");
    assert_eq!(out["timed_out_count"], 0, "{out}");
    assert_eq!(out["results"], serde_json::json!([]), "{out}");
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({ "code": "return document.title", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(out["results"][0]["value"], "bridged", "{out}");
    page.close().await;
}

/// What the answer makes of the built-ins JSON has no form for, as a tool
/// renders them: a Date by its `toJSON`, a Map and a Set as `{}` (as
/// `JSON.stringify` has them), an Error at depth as its name and message.
#[tokio::test(flavor = "multi_thread")]
async fn a_date_a_map_a_set_and_a_nested_error_go_back_as_json() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    viewers_at(&server, 1).await;
    let (_, out) = execute_over_tcp(
        listening.addr,
        serde_json::json!({
            "code": "return { when: new Date(0), m: new Map([[1, 2]]), s: new Set([1]), inner: { e: new Error('deep') } }",
            "timeout_ms": 5000
        }),
    )
    .await;
    assert_eq!(out["results"][0]["ok"], true, "{out}");
    let value = &out["results"][0]["value"];
    assert_eq!(value["when"], "1970-01-01T00:00:00.000Z", "{out}");
    assert_eq!(value["m"], serde_json::json!({}), "{out}");
    assert_eq!(value["s"], serde_json::json!({}), "{out}");
    assert_eq!(value["inner"]["e"]["name"], "Error", "{out}");
    assert_eq!(value["inner"]["e"]["message"], "deep", "{out}");
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}

/// The gate status counts connections as well as pages: a page that reloads
/// leaves the count where it was and moves the sequence, so a tool can tell
/// a page that came back from one that never left.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_status_carries_a_connection_sequence_a_reload_advances() {
    let app = App::new(&files());
    let server = bridged(&app).await;
    let listening = server.listen().await;
    let (page, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    let before = gate_status(&server).await;
    let seq = before["connectionSeq"]
        .as_u64()
        .expect("a connection sequence");
    drop(page);
    viewers_at(&server, 0).await;
    let (_again, _) = server.ws(listening.addr, "/__ws", None).await;
    viewers_at(&server, 1).await;
    let after = gate_status(&server).await;
    assert_eq!(after["viewerCount"], 1, "{after}");
    assert_eq!(after["connectionSeq"], seq + 1, "{after}");
}
