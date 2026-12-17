//! The editor's `lovable:update-progress` narration as state: a `/__ws`
//! socket hears the newest batch's latest frame once the frames kept across
//! a lag of its receiver are through, and a batch whose rebundle never
//! finishes ends when the editor gate lets its hold go, so the editor's
//! "Applying changes" pill does not outlive the batch.

use std::time::Duration;

use crate::listen::{next_text_within, ws, Ws};
use crate::App;

fn update_progress(frame: &str) -> Option<(u64, bool)> {
    let v: serde_json::Value = serde_json::from_str(frame).ok()?;
    (v["event"] == "lovable:update-progress").then(|| {
        (
            v["data"]["batch"].as_u64().unwrap(),
            v["data"]["done"] == true,
        )
    })
}

async fn first_update_progress(socket: &mut Ws) -> Option<(u64, bool)> {
    while let Some(text) = next_text_within(socket, Duration::from_secs(5)).await {
        if let Some(found) = update_progress(&text) {
            return Some(found);
        }
    }
    None
}

/// Every update-progress frame the socket hears before a half second of quiet.
async fn update_progress_until_quiet(socket: &mut Ws) -> Vec<(u64, bool)> {
    let mut heard = Vec::new();
    while let Some(text) = next_text_within(socket, Duration::from_millis(500)).await {
        heard.extend(update_progress(&text));
    }
    heard
}

// Current-thread: each burst below is sent with no await between its frames,
// so the socket's forwarder cannot run before the receiver has lagged.
#[tokio::test]
async fn a_socket_that_lagged_hears_the_newest_batch_after_the_frames_it_kept() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"progress-lag","version":"1.0.0"}"#,
        ),
        ("src/main.js", "console.log(1);\n"),
        ("index.html", crate::INDEX_HTML),
    ]);
    let server = app.serve().await;
    let listening = server.listen().await;
    let progress = &server.built.update_progress;
    let tx = &server.built.reload_tx;
    let filler = serde_json::json!({ "type": "custom", "event": "oj-test:filler" }).to_string();

    let (mut editor, _) = ws(listening.addr, "/__ws", Some("vite-hmr")).await;
    // The connect frames: the forwarder subscribed before it sent them.
    assert!(next_text_within(&mut editor, Duration::from_secs(5))
        .await
        .is_some());

    // Seventy frames into a channel of 64: the receiver skips the first six
    // fillers and keeps the batch's open and done. The state, the done, is
    // sent after the kept frames, not before the open it would be undone by.
    for _ in 0..6 {
        tx.send(filler.clone()).unwrap();
    }
    tx.send(progress.frame(1, "watch", 0, 0, None, false))
        .unwrap();
    for _ in 0..62 {
        tx.send(filler.clone()).unwrap();
    }
    tx.send(progress.frame(1, "watch", 0, 12, Some(0), true))
        .unwrap();
    assert_eq!(
        update_progress_until_quiet(&mut editor).await,
        [(1, false), (1, true), (1, true)]
    );

    // Every frame of two batches skipped with the lag, run 2's done landing
    // after batch 3 opened: the state is the only word of them, and it is
    // batch 3 open, which the late done did not displace.
    tx.send(progress.frame(2, "watch", 0, 0, None, false))
        .unwrap();
    tx.send(progress.frame(3, "watch", 0, 0, None, false))
        .unwrap();
    tx.send(progress.frame(2, "watch", 0, 12, Some(0), true))
        .unwrap();
    for _ in 0..70 {
        tx.send(filler.clone()).unwrap();
    }
    assert_eq!(update_progress_until_quiet(&mut editor).await, [(3, false)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_whose_hold_the_gate_let_go_ends_as_done() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"progress-cap","version":"1.0.0"}"#,
        ),
        (
            "oj.config.json",
            r#"{"server":{"hmrGate":true,"hmrGateMaxHoldMs":500}}"#,
        ),
        (
            "src/main.js",
            "import { color } from \"./color.js\";\nconsole.log(color);\n",
        ),
        ("src/color.js", "export const color = \"c0\";\n"),
        ("index.html", crate::INDEX_HTML),
    ]);
    let server = app.serve().await;
    let listening = server.listen().await;
    let progress = &server.built.update_progress;
    let tx = &server.built.reload_tx;
    // A page has the module: an edit of it is held.
    assert!(server.text("/src/color.js").await.contains("c0"));

    let (mut editor, _) = ws(listening.addr, "/__ws", Some("vite-hmr")).await;
    tx.send(progress.frame(1, "watch", 0, 0, None, false))
        .unwrap();
    assert_eq!(first_update_progress(&mut editor).await, Some((1, false)));

    // The edit is held and nothing flushes it; the rebundle that would send
    // the done frame never does. The gate lets go after its cap, and the
    // batch ends with it.
    app.write(&[("src/color.js", "export const color = \"c1\";\n")]);
    assert_eq!(first_update_progress(&mut editor).await, Some((1, true)));
}
