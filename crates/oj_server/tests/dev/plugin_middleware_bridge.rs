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
      // Vite's listen() comes after createServer: the stub emits it once oj's
      // socket is announced, the port the stand-in dials.
      const listening = new Promise((resolve) =>
        server.httpServer.listening ? resolve() : server.httpServer.once("listening", resolve),
      );
      let walks = 0;
      server.middlewares.use((req, _res, next) => {
        if (!req.url.startsWith("/__")) walks += 1;
        next();
      });
      server.middlewares.use("/__bridge", async (_req, res) => {
        await Promise.all([ready, listening]);
        res.end(String(bridge.address().port));
      });
      server.middlewares.use("/__walks", (_req, res) => res.end(String(walks)));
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
    // What `oj dev` tells the host on binding its socket, to this app's host
    // alone (the process-wide announce would reach every test's host).
    server
        .built
        .plugin_host
        .as_ref()
        .expect("the app has a plugin host")
        .announce_dev_listener(listening.addr.port(), "127.0.0.1");

    let bridge: u16 = server.text("/__bridge").await.trim().parse().unwrap();
    let walks = || async { server.text("/__walks").await.trim().parse::<u32>().unwrap() };
    let before = walks().await;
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
    // One walk: oj served it at the stand-in, and never offered it back.
    assert_eq!(walks().await - before, 1, "walks of the stack for the hit");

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
    // One walk too: oj's miss came back as unclaimed and the walk went on to
    // its end, not into oj and the stack a second time.
    assert_eq!(
        walks().await - before,
        2,
        "walks of the stack for the hit and the miss"
    );
}
