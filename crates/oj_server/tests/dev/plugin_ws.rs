// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A plugin's `server.ws.on("connection")` listener fires for a new client
//! and its `socket.send` reaches that client, and a client custom event
//! reaches `server.ws.on(event)` whose `server.ws.send` reply comes back, on
//! `/__ws` and on a root-dialed vite-hmr socket, over real sockets so hmr.rs's
//! accept and client message routing run.

use std::time::Duration;

use serde_json::json;

use crate::listen::{
    close, custom_event, echoed_protocol, frame_matching, next_frame, send_custom, Ws,
};
use crate::App;

const PLUGINS: &str = r#"export default [{
    name: "ws-echo",
    configureServer(server) {
      server.ws.on("connection", (socket) => {
        socket.send(JSON.stringify({ type: "custom", event: "server:hello", data: { greeted: true } }));
      });
      server.ws.on("client:ping", (data, client) => {
        server.ws.send("server:pong", { echo: data });
      });
    },
  }];
"#;

#[tokio::test(flavor = "multi_thread")]
async fn plugin_ws_connection_and_custom_event_round_trip() {
    let app = App::new(&[
        ("package.json", r#"{"name":"ws-app","version":"1.0.0"}"#),
        ("oj.plugins.mjs", PLUGINS),
        ("src.js", "window.__READY = true;\n"),
        (
            "index.html",
            r#"<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src.js"></script></body></html>"#,
        ),
    ]);
    let server = app.serve().await;
    let listening = server.listen().await;

    let (mut ws, _) = server.ws(listening.addr, "/__ws", None).await;
    assert_eq!(
        custom_event(&mut ws, "server:hello").await,
        json!({ "greeted": true }),
        "server.ws.on('connection') fires for a new client"
    );

    send_custom(&mut ws, "client:ping", json!({ "hello": "world" })).await;
    assert_eq!(
        custom_event(&mut ws, "server:pong").await,
        json!({ "echo": { "hello": "world" } }),
        "plugin ws.on -> ws.send round-trips to the client"
    );
    close(ws).await;

    // The same relay must work for a client on the vite-hmr socket at the root.
    let (mut vws, res) = server.ws(listening.addr, "/", Some("vite-hmr")).await;
    assert_eq!(
        echoed_protocol(&res),
        Some("vite-hmr"),
        "vite-hmr socket opens on /"
    );
    assert_eq!(next_frame(&mut vws).await["type"], "connected");
    send_custom(&mut vws, "client:ping", json!({ "hello": "vite" })).await;
    assert_eq!(
        custom_event(&mut vws, "server:pong").await,
        json!({ "echo": { "hello": "vite" } }),
        "plugin ws relay round-trips over the vite-hmr socket"
    );
    close(vws).await;
}

/// Drain through the plugin's reply, rejecting both a copied client request
/// and a forged server event. The reply is a barrier: the sending socket has
/// processed all earlier client frames before it can dispatch client:ping.
async fn pong_without_client_frames(ws: &mut Ws, expected: &serde_json::Value) {
    let pong = frame_matching(ws, "plugin server:pong", |frame| {
        if frame["type"] == "custom" {
            assert_ne!(frame["event"], "client:ping", "client data leaked: {frame}");
            assert_ne!(
                frame["event"], "unhandled:event",
                "unhandled client event leaked: {frame}"
            );
        }
        frame["type"] == "custom" && frame["event"] == "server:pong"
    })
    .await;
    assert_eq!(
        pong["data"],
        json!({ "echo": expected }),
        "only the plugin may send server:pong"
    );
}

async fn check_custom_event_isolation(sender: &mut Ws, peer: &mut Ws, from: &str) {
    let data = json!({ "from": from, "private": "client payload" });
    send_custom(sender, "unhandled:event", data.clone()).await;
    send_custom(sender, "server:pong", json!({ "forged": true })).await;
    send_custom(sender, "client:ping", data.clone()).await;
    // Neither the sender nor another socket gets an implicit echo. Both get
    // the plugin's deliberate ws.send, with the original request data intact.
    pong_without_client_frames(peer, &data).await;
    pong_without_client_frames(sender, &data).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn client_custom_events_are_server_bound_on_every_hmr_endpoint() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"ws-isolation","version":"1.0.0"}"#,
        ),
        ("oj.plugins.mjs", PLUGINS),
        (
            "oj.config.json",
            r#"{"server":{"hmr":{"path":"/custom-hmr"}}}"#,
        ),
        ("src/main.js", "window.__READY = true;\n"),
        ("index.html", crate::INDEX_HTML),
    ]);
    let server = app.serve().await;
    let listening = server.listen().await;
    let endpoints = [
        ("/__ws", None),
        ("/", Some("vite-hmr")),
        ("/custom-hmr", None),
    ];

    // Same-endpoint and cross-endpoint peers, using the Origin-less/token-less
    // native clients that can reach an exposed listener.
    for (a_path, a_protocol) in endpoints {
        for (b_path, b_protocol) in endpoints {
            let (mut a, _) = server.ws(listening.addr, a_path, a_protocol).await;
            let (mut b, _) = server.ws(listening.addr, b_path, b_protocol).await;
            check_custom_event_isolation(&mut a, &mut b, a_path).await;
            check_custom_event_isolation(&mut b, &mut a, b_path).await;
            close(a).await;
            close(b).await;
        }
    }
}

/// Vite's notifyListeners settles each listener apart: one `hot.on` listener
/// throwing costs the others nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_throwing_hot_on_listener_does_not_cost_the_next_one_the_frame() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&[
        ("package.json", r#"{"name":"ws-app","version":"1.0.0"}"#),
        ("oj.plugins.mjs", PLUGINS),
        (
            "src.js",
            "import { createHotContext } from \"/@vite/client\";\nconst hot = createHotContext(\"/src.js\");\nwindow.__first = false; window.__second = false;\nhot.on(\"server:pong\", () => { window.__first = true; throw new Error(\"first listener\"); });\nhot.on(\"server:pong\", () => { window.__second = true; });\nwindow.__hot = hot;\nwindow.__READY = true;\n",
        ),
        (
            "index.html",
            r#"<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src.js"></script></body></html>"#,
        ),
    ]);
    let server = app.serve().await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    // The socket opens in its own time: ask until the reply came.
    for _ in 0..50 {
        page.eval::<bool>("(window.__hot.send('client:ping', { n: 1 }), true)")
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        if page.eval::<bool>("window.__first === true").await {
            break;
        }
    }
    assert!(
        page.eval::<bool>("window.__first === true").await,
        "the reply never came"
    );
    assert!(
        page.eval::<bool>("window.__second === true").await,
        "the second listener lost the frame to the first's throw"
    );
    page.close().await;
}

/// Vite's transport awaits the connection: a `hot.send` from a module that
/// evaluates before the socket opened still reaches the server.
#[tokio::test(flavor = "multi_thread")]
async fn a_hot_send_from_module_evaluation_waits_for_the_socket() {
    if crate::browser::skip() {
        return;
    }
    let app = App::new(&[
        ("package.json", r#"{"name":"ws-app","version":"1.0.0"}"#),
        ("oj.plugins.mjs", PLUGINS),
        (
            "src.js",
            "import { createHotContext } from \"/@vite/client\";\nconst hot = createHotContext(\"/src.js\");\nhot.on(\"server:pong\", (d) => { window.__pong = d; });\nhot.send(\"client:ping\", { early: true });\nwindow.__READY = true;\n",
        ),
        (
            "index.html",
            r#"<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src.js"></script></body></html>"#,
        ),
    ]);
    let server = app.serve().await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for("window.__READY === true", Duration::from_secs(20))
        .await;
    assert!(
        page.poll(
            "window.__pong && window.__pong.echo && window.__pong.echo.early === true",
            Duration::from_secs(5)
        )
        .await,
        "the early send was dropped: {:?}",
        page.console()
    );
    page.close().await;
}
