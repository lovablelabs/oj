// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj dev --forward-console-log=<path>`: every `server.forwardConsole`
//! event a page sends lands in the file as one JSON line, the file is this
//! server's (created empty at boot, its directory with it), and the flag
//! turns forwarding on over a config that had it off, keeping the levels the
//! config names. The browser case skips without Chrome.

use std::path::Path;
use std::time::Duration;

use futures_util::SinkExt;
use tokio_tungstenite::tungstenite::Message;

use crate::listen::{Ws, WAIT};
use crate::{App, Server, INDEX_HTML};

fn files() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "package.json",
            r#"{"name":"forward-console-log-app","version":"1.0.0"}"#,
        ),
        (
            "src/main.js",
            "window.__READY = true;\nconsole.error(\"boom-console\", { n: 1 });\nsetTimeout(() => { throw new Error(\"boom-from-page\"); });\n",
        ),
        ("index.html", INDEX_HTML),
    ]
}

async fn logging(app: &App, log: &Path) -> Server {
    let mut dev = app.dev();
    dev.forward_console_log = Some(log.to_path_buf());
    crate::serve(dev).await
}

/// The file's JSON lines once there are `count` of them.
async fn lines_at(log: &Path, count: usize) -> Vec<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| {
                serde_json::from_str(l).unwrap_or_else(|e| panic!("not a JSON line ({e}): {l}"))
            })
            .collect();
        if lines.len() >= count {
            return lines;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the log never reached {count} lines:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn page_forwards(page: &mut Ws, data: serde_json::Value) {
    let frame =
        serde_json::json!({ "type": "custom", "event": "vite:forward-console", "data": data });
    page.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn each_forwarded_event_is_one_json_line_with_its_arrival() {
    let app = App::new(&files());
    let log = app.root.join("logs/nested/forward-console.jsonl");
    let before = oj_server::hmr_now();
    let server = logging(&app, &log).await;
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "",
        "created empty, directory and all"
    );
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    page_forwards(
        &mut page,
        serde_json::json!({ "type": "error", "data": { "name": "Error", "message": "boom", "stack": "Error: boom\n    at x" } }),
    )
    .await;
    page_forwards(
        &mut page,
        serde_json::json!({ "type": "log", "data": { "level": "warn", "message": "careful" } }),
    )
    .await;
    page_forwards(
        &mut page,
        serde_json::json!({ "type": "unhandled-rejection", "data": { "name": "Error", "message": "later" } }),
    )
    .await;
    let lines = lines_at(&log, 3).await;
    assert_eq!(lines[0]["type"], "error");
    assert_eq!(lines[0]["data"]["message"], "boom");
    assert_eq!(lines[0]["data"]["stack"], "Error: boom\n    at x");
    assert_eq!(lines[1]["type"], "log");
    assert_eq!(lines[1]["data"]["level"], "warn");
    assert_eq!(lines[1]["data"]["message"], "careful");
    assert_eq!(lines[2]["type"], "unhandled-rejection");
    assert_eq!(lines[2]["data"]["message"], "later");
    for line in &lines {
        let at = line["receivedAt"].as_u64().expect("epoch milliseconds");
        assert!(at >= before && at <= oj_server::hmr_now() + 1, "{line}");
        assert_eq!(
            line.as_object().unwrap().len(),
            3,
            "type, data, receivedAt: {line}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_truncates_what_an_earlier_server_wrote() {
    let app = App::new(&files());
    let log = app.root.join("forward-console.jsonl");
    std::fs::write(
        &log,
        "{\"type\":\"log\",\"data\":{\"message\":\"stale\"},\"receivedAt\":1}\n",
    )
    .unwrap();
    let server = logging(&app, &log).await;
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "");
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    page_forwards(
        &mut page,
        serde_json::json!({ "type": "log", "data": { "level": "error", "message": "fresh" } }),
    )
    .await;
    let lines = lines_at(&log, 1).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["data"]["message"], "fresh");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_past_the_line_cap_is_replaced_by_one_that_says_so() {
    let app = App::new(&files());
    let log = app.root.join("forward-console.jsonl");
    let server = logging(&app, &log).await;
    let listening = server.listen().await;
    let (mut page, _) = server.ws(listening.addr, "/__ws", None).await;
    let flood = "x".repeat(300 * 1024);
    page_forwards(
        &mut page,
        serde_json::json!({ "type": "log", "data": { "level": "error", "message": flood } }),
    )
    .await;
    page_forwards(
        &mut page,
        serde_json::json!({ "type": "log", "data": { "level": "error", "message": "after" } }),
    )
    .await;
    let lines = lines_at(&log, 2).await;
    assert_eq!(lines[0]["type"], "log");
    assert!(
        lines[0]["data"]["dropped"]
            .as_str()
            .unwrap()
            .starts_with("a line of "),
        "{}",
        lines[0]
    );
    assert!(
        std::fs::metadata(&log).unwrap().len() < 4096,
        "the flood never reached the file"
    );
    assert_eq!(lines[1]["data"]["message"], "after");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_flag_turns_forwarding_on_over_the_config_keeping_its_levels() {
    let app = App::new(&files());
    // Under an agent environment (or the gate, or OJ_FORWARD_CONSOLE) the
    // default is on already: only then is the baseline nothing to assert.
    let knobs = &oj_env::get().knobs;
    if knobs.agent_env || knobs.hmr_gate || knobs.forward_console.is_some() {
        eprintln!("the environment turns forwarding on by itself: the baseline is not checked");
    } else {
        let plain = app.serve().await;
        assert!(
            plain
                .text("/@oj/client.js")
                .await
                .contains("const forwardConsole = {\"enabled\":false"),
            "without the flag forwarding is off here"
        );
    }
    let log = app.root.join("forward-console.jsonl");
    let server = logging(&app, &log).await;
    let client = server.text("/@oj/client.js").await;
    let resolved = client
        .lines()
        .find_map(|l| l.strip_prefix("const forwardConsole = "))
        .expect("the client carries its forwardConsole setting");
    let resolved: serde_json::Value = serde_json::from_str(resolved.trim_end_matches(';')).unwrap();
    assert_eq!(resolved["enabled"], true, "{resolved}");
    assert_eq!(resolved["unhandledErrors"], true, "{resolved}");
    assert_eq!(resolved["logLevels"], serde_json::json!(["error", "warn"]));

    // A config that turned forwarding off (as one read from Vite looks,
    // carrying Vite's default) does not stand against the flag.
    let off = App::new(&files());
    off.write(&[("oj.config.json", r#"{"server":{"forwardConsole":false}}"#)]);
    let server = logging(&off, &off.root.join("forward-console.jsonl")).await;
    assert!(
        server
            .text("/@oj/client.js")
            .await
            .contains("const forwardConsole = {\"enabled\":true"),
        "the flag turns forwarding on over a config's false"
    );
    // The levels a config names are kept.
    let quiet = App::new(&files());
    quiet.write(&[(
        "oj.config.json",
        r#"{"server":{"forwardConsole":{"unhandledErrors":false,"logLevels":["warn"]}}}"#,
    )]);
    let log = quiet.root.join("forward-console.jsonl");
    let server = logging(&quiet, &log).await;
    let client = server.text("/@oj/client.js").await;
    let resolved = client
        .lines()
        .find_map(|l| l.strip_prefix("const forwardConsole = "))
        .expect("the client carries its forwardConsole setting");
    let resolved: serde_json::Value = serde_json::from_str(resolved.trim_end_matches(';')).unwrap();
    assert_eq!(resolved["enabled"], true, "{resolved}");
    assert_eq!(resolved["unhandledErrors"], true, "{resolved}");
    assert_eq!(
        resolved["logLevels"],
        serde_json::json!(["warn"]),
        "{resolved}"
    );
    assert!(log.exists(), "the file is this server's");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_that_cannot_be_created_fails_the_boot() {
    let app = App::new(&files());
    let mut dev = app.dev();
    // A file where the directory would have to be: created on no platform.
    std::fs::write(app.root.join("taken"), "a file").unwrap();
    dev.forward_console_log = Some(app.root.join("taken/forward-console.jsonl"));
    let err = match dev.build_app().await {
        Ok(_) => panic!("the server booted with a log it cannot write"),
        Err(err) => format!("{err:#}"),
    };
    assert!(err.contains("--forward-console-log"), "{err}");
    assert!(err.contains("cannot create the file"), "{err}");
}

/// The real dev client under the flag, with no agent environment to turn
/// forwarding on: a console.error and an uncaught throw both reach the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_pages_console_error_and_uncaught_throw_reach_the_file() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    let log = app.root.join("forward-console.jsonl");
    let server = logging(&app, &log).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    let lines = lines_at(&log, 2).await;
    let logged = lines
        .iter()
        .find(|l| l["type"] == "log")
        .expect("the console.error line");
    assert_eq!(logged["data"]["level"], "error");
    assert!(
        logged["data"]["message"]
            .as_str()
            .unwrap()
            .starts_with("boom-console {\"n\":1}"),
        "{logged}"
    );
    let thrown = lines
        .iter()
        .find(|l| l["type"] == "error")
        .expect("the uncaught throw's line");
    assert_eq!(thrown["data"]["name"], "Error");
    assert_eq!(thrown["data"]["message"], "boom-from-page");
    assert!(
        thrown["data"]["stack"]
            .as_str()
            .unwrap()
            .contains("main.js"),
        "{thrown}"
    );
    page.close().await;
}

/// The third event kind, and the levels: an unhandled rejection is a line of
/// its own; `console.log` is not forwarded under the bare flag (error and
/// warn are the levels unsaid), and is once a config names `log`.
#[tokio::test(flavor = "multi_thread")]
async fn an_unhandled_rejection_is_logged_and_console_log_only_when_the_config_names_it() {
    if crate::browser::skip() {
        return;
    }
    let main = "window.__READY = true;\nconsole.log(\"quiet-line\");\nconsole.warn(\"warn-line\");\nPromise.reject(new Error(\"boom-rejection\"));\n";
    let app = App::new(&files());
    app.write(&[("src/main.js", main)]);
    let log = app.root.join("forward-console.jsonl");
    let server = logging(&app, &log).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    let lines = lines_at(&log, 2).await;
    let rejected = lines
        .iter()
        .find(|l| l["type"] == "unhandled-rejection")
        .expect("the rejection's line");
    assert_eq!(rejected["data"]["message"], "boom-rejection", "{rejected}");
    assert!(
        lines.iter().any(|l| l["data"]["level"] == "warn"),
        "{lines:?}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        !text.contains("quiet-line"),
        "console.log is not a default level:\n{text}"
    );
    page.close().await;

    let named = App::new(&files());
    named.write(&[
        ("src/main.js", main),
        (
            "oj.config.json",
            r#"{"server":{"forwardConsole":{"logLevels":["log"]}}}"#,
        ),
    ]);
    let log = named.root.join("forward-console.jsonl");
    let server = logging(&named, &log).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    let lines = lines_at(&log, 2).await;
    assert!(
        lines
            .iter()
            .any(|l| l["data"]["level"] == "log" && l["data"]["message"] == "quiet-line"),
        "the config's level is kept: {lines:?}"
    );
    page.close().await;
}

/// Vite's formatConsoleArgs prints a cycle as `[Circular]` inside the object
/// and keeps a BigInt's `n` under `%s`; this client prints JSON-shaped, and
/// neither may collapse to `[object Object]` or lose the `n`.
#[tokio::test(flavor = "multi_thread")]
async fn a_cyclic_argument_and_a_bigint_under_s_are_forwarded_whole() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    app.write(&[(
        "src/main.js",
        "const c = { a: 1 }; c.self = c;\nconsole.error(\"cyc\", c);\nconsole.error(\"%s\", 10n);\nconsole.error(\"fn\", function named() {});\nwindow.__READY = true;\n",
    )]);
    let log = app.root.join("forward-console.jsonl");
    let server = logging(&app, &log).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    let lines = lines_at(&log, 3).await;
    let messages: Vec<&str> = lines
        .iter()
        .filter_map(|l| l["data"]["message"].as_str())
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("cyc ") && m.contains("[Circular]") && m.contains("\"a\":1")),
        "{messages:?}"
    );
    assert!(messages.iter().any(|m| *m == "10n"), "{messages:?}");
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("fn ") && m.contains("[Function: named]")),
        "{messages:?}"
    );
    page.close().await;
}

/// Vite's truncateConsoleMessage never splits a surrogate pair. A message
/// cut inside one is not a JSON string the server can read: the line must
/// still arrive, shortened.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_cut_at_the_cap_inside_a_surrogate_pair_still_arrives() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&files());
    app.write(&[(
        "src/main.js",
        "console.error(\"x\".repeat(4095) + \"\\u{1F600}\");\nwindow.__READY = true;\n",
    )]);
    let log = app.root.join("forward-console.jsonl");
    let server = logging(&app, &log).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    let lines = lines_at(&log, 1).await;
    assert_eq!(lines[0]["data"]["level"], "error", "{}", lines[0]);
    let message = lines[0]["data"]["message"].as_str().unwrap();
    assert!(message.starts_with("xxxx"), "{message}");
    assert!(message.ends_with('…'), "shortened, and said so: {message}");
    assert!(
        !message.contains('\u{FFFD}'),
        "a replacement char where the pair was split: {message}"
    );
    page.close().await;
}
