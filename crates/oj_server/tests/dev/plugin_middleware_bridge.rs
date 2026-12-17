// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A plugin that calls `server.middlewares(req, res)` itself, with a request
//! of its own making (as @cloudflare/vite-plugin's `ASSETS` binding and its
//! workerd-to-node bridge do), counts on Vite's own middlewares under the
//! plugins' to serve what nothing above claimed. Those are oj's: the host
//! hands such a request to oj's listener, which serves the file, and a miss
//! there is a 404, not a second walk of the stack.

use std::time::Duration;

use crate::{App, INDEX_HTML};

const CONFIG: &str = r#"import http from "node:http";

export default {
  plugins: [{
    name: "bridge",
    configureServer(server) {
      // A request from elsewhere (workerd, say) handed to the stack whole.
      const bridge = http.createServer((req, res) => server.middlewares(req, res));
      const ready = new Promise((resolve) => bridge.listen(0, "127.0.0.1", resolve));
      server.middlewares.use("/__bridge", async (_req, res) => {
        await ready;
        res.end(String(bridge.address().port));
      });
    },
  }],
};
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_request_a_plugin_hands_the_stack_itself_is_served_by_oj_when_nothing_claims_it() {
    let app = App::new(&[
        ("package.json", r#"{"name":"bridge-app","version":"1.0.0"}"#),
        ("index.html", INDEX_HTML),
        ("src/main.js", "export {};\n"),
        ("public/hello.txt", "hello-from-public\n"),
        ("vite.config.mjs", CONFIG),
    ]);
    let server = app.serve().await;
    crate::plugin_middleware::middleware_ready(&server).await;
    let listening = server.listen().await;
    // What `oj dev` tells the host on binding its socket. Every host in this
    // process hears it; the requests below follow at once.
    oj_server::plugins::dev_listener_bound(listening.addr.port(), "127.0.0.1");

    let bridge: u16 = server.text("/__bridge").await.trim().parse().unwrap();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let hello = client
        .get(format!("http://127.0.0.1:{bridge}/hello.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(hello.status(), 200, "the public file through the stack");
    assert_eq!(hello.text().await.unwrap().trim(), "hello-from-public");

    let missing = client
        .get(format!("http://127.0.0.1:{bridge}/missing.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        missing.status(),
        404,
        "a miss is a 404, not a loop between oj and the stack"
    );
}
