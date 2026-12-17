//! The editor's `lovable:update-progress` narration as state: a `/__ws`
//! socket hears the newest batch's latest frame as it connects, so an editor
//! that connected mid-batch, or whose socket missed the done frame, converges
//! on the server's view instead of keeping its "Applying changes" pill up.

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

#[tokio::test(flavor = "multi_thread")]
async fn a_socket_that_connects_hears_the_newest_batch_as_it_stands() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"progress-state","version":"1.0.0"}"#,
        ),
        ("src/main.js", "console.log(1);\n"),
        ("index.html", crate::INDEX_HTML),
    ]);
    let server = app.serve().await;
    let listening = server.listen().await;
    let progress = &server.built.update_progress;

    // Batch 1 opened, batch 2 opened behind it, then run 1's done lands late:
    // batch 2 is the state, still open.
    progress.frame(1, "watch", 0, 0, None, false);
    progress.frame(2, "watch", 0, 0, None, false);
    progress.frame(1, "watch", 0, 12, Some(0), true);
    let (mut editor, _) = ws(listening.addr, "/__ws", Some("vite-hmr")).await;
    assert_eq!(first_update_progress(&mut editor).await, Some((2, false)));

    // Run 2 ends while this socket is not listening: an editor whose socket
    // comes back still hears the batch done.
    progress.frame(2, "watch", 0, 12, Some(0), true);
    let (mut late, _) = ws(listening.addr, "/__ws", Some("vite-hmr")).await;
    assert_eq!(first_update_progress(&mut late).await, Some((2, true)));
}
