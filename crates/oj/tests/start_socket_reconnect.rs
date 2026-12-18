// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A Start page whose dev server is gone leaves it alone while the tab is
//! hidden, backs off while the tab is shown, and comes back.
//!
//! The live-reload client used to open a new socket a second after every
//! close, for as long as the page lived, hidden or not (a timer set from a
//! close handler is no timer chain, so the browser never throttles it): a
//! tab left open on a server gone for good sent it an upgrade a second. The
//! reconnect schedule the clients share (socket-watchdog.js) makes no
//! attempt while the page is hidden, one at once when it is shown, then
//! backs off from 1s to 5s with jitter. [`SilentProxy::refuse`] plays the
//! server gone for good and counts the attempts; the page's
//! `document.visibilityState` is the test's to set. Skips without Chrome,
//! unless `OJ_REQUIRE_BROWSER` is set.

#[path = "../../oj_server/tests/dev/browser.rs"]
#[allow(dead_code)]
mod browser;
#[path = "../../oj_server/tests/dev/silent_proxy.rs"]
#[allow(dead_code)]
mod silent_proxy;
#[allow(dead_code)]
mod start_app;

use std::time::Duration;

use browser::Page;
use silent_proxy::SilentProxy;
use start_app::{app, Server, WAIT};

const WIDGET: &str = "src/widgets/glob-widget.jsx";
const SHOWN: &str = "(document.querySelector('[data-testid=\"glob-jsx\"]')?.textContent ?? '')";

fn widget(original: &str, text: &str) -> String {
    let source = original.replace("\"jsxglob:\"", &serde_json::to_string(text).unwrap());
    assert_ne!(source, original, "the widget's text marker moved");
    source
}

fn shows(text: &str) -> String {
    format!("{SHOWN}.includes({})", serde_json::to_string(text).unwrap())
}

/// The page hydrated and its socket open.
async fn hydrated(page: &Page) {
    page.wait_for(
        "document.querySelector('[data-testid=\"client-mounted\"]')?.textContent.trim() === 'client-mounted-ok'",
        WAIT,
    )
    .await;
    page.wait_for(&format!("{OPEN_SOCKETS} === 1"), WAIT).await;
}

/// Keeps the document's dev server sockets in `window.__ojSockets`, and puts
/// `document.visibilityState` under the test's control: `__ojShow(false)`
/// hides the page, `__ojShow(true)` shows it, each with its visibilitychange.
const HOOKS: &str = r#"window.__ojSockets = []; const Ws = WebSocket; window.WebSocket = class extends Ws { constructor(...a) { super(...a); if (String(a[0]).includes('/@oj-start/hmr')) window.__ojSockets.push(this); } }; Object.defineProperty(Document.prototype, "visibilityState", { configurable: true, get() { return window.__ojHidden ? "hidden" : "visible"; } }); Object.defineProperty(Document.prototype, "hidden", { configurable: true, get() { return !!window.__ojHidden; } }); window.__ojShow = (shown) => { window.__ojHidden = !shown; document.dispatchEvent(new Event("visibilitychange")); };"#;

/// The document's dev server sockets still open.
const OPEN_SOCKETS: &str = "window.__ojSockets.filter((s) => s.readyState === 1).length";

/// `attempts` reaches `n` within `within`.
async fn attempts_reach(proxy: &SilentProxy, n: u64, within: Duration) -> bool {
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
    let Some(app) = app("reconnect-hidden") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let root = app.0.clone();
    let original = std::fs::read_to_string(root.join(WIDGET)).unwrap();
    let dev = Server::oj_dev(&root);
    let proxy = SilentProxy::start(dev.port).await;
    let page = Page::open_with_script(&proxy.url("/"), Some(HOOKS)).await;
    hydrated(&page).await;

    // The tab goes to the background, then its server goes away: the
    // socket closes, and the hidden page does nothing about it.
    page.eval::<bool>("(__ojShow(false), true)").await;
    proxy.refuse();
    page.wait_for("window.__ojSockets.every((s) => s.readyState === 3)", WAIT)
        .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        proxy.attempts(),
        0,
        "a hidden page dialed its gone dev server\n{}",
        dev.output()
    );
    let sockets: u32 = page.eval("window.__ojSockets.length").await;
    assert_eq!(sockets, 1, "a hidden page opened {sockets} sockets");

    // Shown again: one attempt at once, then a backoff. A fixed second
    // would make eight in the window; 1s, 2s, 4s, 5s with ±50% jitter make
    // at most six, the first included.
    page.eval::<bool>("(__ojShow(true), true)").await;
    assert!(
        attempts_reach(&proxy, 1, Duration::from_secs(2)).await,
        "the page shown again made no attempt"
    );
    tokio::time::sleep(Duration::from_secs(8)).await;
    let attempts = proxy.attempts();
    assert!(
        (2..=6).contains(&attempts),
        "{attempts} attempts in 8s of a visible page (one a second: eight; backed off: two to six)"
    );

    // The server is back: the next attempt opens, and the edit after that
    // arrives through the new socket.
    proxy.restore();
    page.wait_for(&format!("{OPEN_SOCKETS} === 1"), Duration::from_secs(15))
        .await;
    std::fs::write(root.join(WIDGET), widget(&original, "after-return:")).unwrap();
    page.wait_for(&shows("after-return:"), WAIT).await;
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}
