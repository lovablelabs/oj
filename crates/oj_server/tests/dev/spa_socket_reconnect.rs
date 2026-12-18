// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A Vite-protocol page whose dev server is gone leaves it alone while the
//! tab is hidden, backs off while the tab is shown, and comes back.
//!
//! The client used to ping a lost server every second for as long as the
//! page lived, hidden or not (a timer set from a close handler is no timer
//! chain, so the browser never throttles it): a tab left open on a server
//! gone for good dialed it 86,400 times a day. The reconnect schedule the
//! clients share (socket-watchdog.js) makes no attempt while the page is
//! hidden, one at once when it is shown, then backs off from 1s to 5s with
//! jitter. [`SilentProxy::refuse`] plays the server gone for good and counts
//! the attempts; the page's `document.visibilityState` is the test's to set.

use std::time::Duration;

use crate::browser::Page;
use crate::require_fixture;
use crate::spa_socket_keepalive::{app_behind_proxy, app_tsx, h1_is, said, RECORD_LOG, WAIT};

/// `document.visibilityState` under the test's control: `__ojShow(false)`
/// hides the page, `__ojShow(true)` shows it, each with its visibilitychange.
const VISIBILITY: &str = r#"Object.defineProperty(Document.prototype, "visibilityState", { configurable: true, get() { return window.__ojHidden ? "hidden" : "visible"; } }); Object.defineProperty(Document.prototype, "hidden", { configurable: true, get() { return !!window.__ojHidden; } }); window.__ojShow = (shown) => { window.__ojHidden = !shown; document.dispatchEvent(new Event("visibilitychange")); };"#;

/// The console said a line containing `text` (across reloads).
fn said_line(text: &str) -> String {
    format!(
        "JSON.parse(sessionStorage.getItem('said') || '[]').some((line) => line.includes({}))",
        serde_json::to_string(text).unwrap()
    )
}

/// `attempts` reaches `n` within `within`.
async fn attempts_reach(
    proxy: &crate::silent_proxy::SilentProxy,
    n: u64,
    within: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while proxy.attempts() < n {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_page_leaves_a_gone_dev_server_alone_and_backs_off_once_shown() {
    require_fixture!("react", "react-dom", "scheduler");
    let Some((app, _server, _listening, proxy)) = app_behind_proxy(None).await else {
        return;
    };
    let script = format!("{RECORD_LOG}{VISIBILITY}");
    let page = Page::open_with_script(&proxy.url("/"), Some(&script)).await;
    page.wait_for(&h1_is("v1"), WAIT).await;
    page.wait_for(&said_line("dev server connected"), WAIT)
        .await;

    // The tab goes to the background, then its server goes away: one ping
    // at once, as Vite's client makes (a server already back reloads the
    // page now), and nothing more while hidden.
    page.eval::<bool>("(__ojShow(false), true)").await;
    proxy.refuse();
    page.wait_for(&said_line("connection lost, polling for restart"), WAIT)
        .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        proxy.attempts(),
        1,
        "a hidden page dialed its gone dev server past the ping at the loss: {:?}",
        said(&page).await
    );

    // Shown again: one attempt at once, then a backoff. A fixed second
    // would make eight in the window; 1s, 2s, 4s, 5s with ±50% jitter make
    // at most six, the first included.
    page.eval::<bool>("(__ojShow(true), true)").await;
    assert!(
        attempts_reach(&proxy, 1, Duration::from_secs(2)).await,
        "the page shown again made no attempt: {:?}",
        said(&page).await
    );
    tokio::time::sleep(Duration::from_secs(8)).await;
    let attempts = proxy.attempts();
    assert!(
        (2..=6).contains(&attempts),
        "{attempts} attempts in 8s of a visible page (one a second: eight; backed off: two to six)"
    );

    // The server is back: the next ping answers, the page reloads onto it,
    // and the edit after that arrives through the new socket. The console
    // record is cleared first: the lines waited for must be the reloaded
    // document's, not the first one's.
    page.eval::<bool>("(sessionStorage.setItem('said', '[]'), true)")
        .await;
    proxy.restore();
    page.wait_for(
        &said_line("dev server restarted, reloading"),
        Duration::from_secs(15),
    )
    .await;
    page.wait_for(&h1_is("v1"), WAIT).await;
    page.wait_for(&said_line("dev server connected"), WAIT)
        .await;
    app.write(&[("src/App.tsx", &app_tsx("v2"))]);
    page.wait_for(&h1_is("v2"), WAIT).await;
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}

/// A page that never had a connection (its server was gone before its
/// first socket opened) waits the same way: hidden, nothing after the first
/// refusal; shown, an attempt at once, which connects.
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_page_that_never_connected_waits_to_be_shown_before_its_next_try() {
    require_fixture!("react", "react-dom", "scheduler");
    let Some((app, _server, _listening, proxy)) = app_behind_proxy(None).await else {
        return;
    };
    // Nothing listens here: the page's first socket is refused at once.
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // Hidden from the start, and the first socket dials the dead port.
    let script = format!(
        "{RECORD_LOG}{VISIBILITY}window.__ojHidden = true; window.__ojSockets = []; \
         const Ws = WebSocket; window.WebSocket = class extends Ws {{ constructor(url, ...a) {{ \
         const dialed = window.__ojSockets.length ? url : String(url).replace(/^(wss?:\\/\\/[^/:]+):\\d+/, \"$1:{dead}\"); \
         super(dialed, ...a); window.__ojSockets.push(this); }} }};"
    );
    let page = Page::open_with_script(&proxy.url("/"), Some(&script)).await;
    page.wait_for(&h1_is("v1"), WAIT).await;
    page.wait_for(&said_line("dev server disconnected, reconnecting"), WAIT)
        .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let sockets: u32 = page.eval("window.__ojSockets.length").await;
    assert_eq!(
        sockets,
        1,
        "a hidden page tried again: {:?}",
        said(&page).await
    );

    page.eval::<bool>("(__ojShow(true), true)").await;
    page.wait_for(&said_line("dev server connected"), Duration::from_secs(5))
        .await;
    let sockets: u32 = page.eval("window.__ojSockets.length").await;
    assert_eq!(sockets, 2, "the page shown again opened {sockets} sockets");
    app.write(&[("src/App.tsx", &app_tsx("v2"))]);
    page.wait_for(&h1_is("v2"), WAIT).await;
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}
