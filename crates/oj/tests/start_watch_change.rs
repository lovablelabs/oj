// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

#[allow(dead_code)]
mod start_app;

use std::time::Duration;

use futures_util::StreamExt;
use start_app::{app_from, Server, WAIT};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_decision(socket: &mut Socket) -> serde_json::Value {
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if frame["type"] == "full-reload" || frame["type"] == "update" {
            return frame;
        }
    }
    panic!("the editor socket closed before an update");
}

fn resource(server: &Server) -> String {
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "resources/read",
        "params": { "uri": "ui://widget/main" },
    })
    .to_string();
    let (status, _, body) = server.fetch_with_body(
        "POST",
        "/mcp",
        &[("Content-Type", "application/json".into())],
        request.as_bytes(),
    );
    assert_eq!(
        status,
        200,
        "{}\n{}",
        String::from_utf8_lossy(&body),
        server.output()
    );
    let response: serde_json::Value = serde_json::from_slice(&body).unwrap();
    response["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn source_is_fresh_after_reload(watched: bool) {
    let spec = if watched {
        "./generated.ts?view"
    } else {
        "./label.ts"
    };
    let Some(app) = app_from(
        if watched { "post-watched-source" } else { "post-direct-source" },
        &[
            ("package.json", r#"{"private":true,"type":"module","dependencies":{"@tanstack/react-start":"*","@tanstack/react-router":"*","react":"*","react-dom":"*"}}"#.into()),
            ("src/router.tsx", "import { createRouter } from '@tanstack/react-router'; import { Route } from './routes/__root'; export function getRouter() { return createRouter({ routeTree: Route }); }".into()),
            ("src/routes/__root.tsx", "import { createRootRoute } from '@tanstack/react-router'; export const Route = createRootRoute();".into()),
            ("src/client-entry.ts", "export {};".into()),
            ("src/generated.ts", "export default 'uncompiled';".into()),
            ("vite.config.ts", r#"
import { defineConfig } from "vite";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
const file = resolve("src/label.txt");
const builds = new Map();
export default defineConfig({ plugins: [{
  name: "cached-widget",
  async load(id) {
    if (!id.endsWith("?view")) return null;
    let pending = builds.get(id);
    if (!pending) {
      console.log("widget-build");
      pending = readFile(file, "utf8");
      builds.set(id, pending);
    }
    const html = await pending;
    this.addWatchFile(file);
    return "export default " + JSON.stringify(html);
  },
  async watchChange(changed) {
    if (changed !== file) return;
    console.log("widget-watch-start");
    while (await readFile(resolve(".git/watch-release"), "utf8").catch(() => null) !== "release") {
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    builds.clear();
    console.log("widget-watch-change");
  },
}, tanstackStart({ server: { entry: "ssr-entry" }, client: { entry: "client-entry" } })] });
"#.into()),
            ("src/ssr-entry.ts", format!(r#"
let requests = 0;
export default {{ async fetch(request) {{
  if (new URL(request.url).pathname === '/') return new Response('ready');
  if (new URL(request.url).pathname === '/counter') return new Response(String(++requests));
  const rpc = await request.json();
  const {{ default: html }} = await import({});
  return Response.json({{ jsonrpc: '2.0', id: rpc.id, result: {{ contents: [{{ uri: rpc.params.uri, mimeType: 'text/html', text: html }}] }} }});
}} }};
"#, serde_json::to_string(spec).unwrap())),
        ],
    ) else { return; };
    let file = app.0.join(if watched {
        "src/label.txt"
    } else {
        "src/label.ts"
    });
    let save = |label: &str| {
        std::fs::write(
            &file,
            if watched {
                label.to_string()
            } else {
                format!("export default {};", serde_json::to_string(label).unwrap())
            },
        )
        .unwrap()
    };
    save("first");
    let release = app.0.join(".git/watch-release");
    std::fs::create_dir_all(release.parent().unwrap()).unwrap();
    let server = Server::oj_dev_with(&app.0, &[("DEBUG", "oj:boot")]);
    tokio::time::timeout(WAIT, async {
        while !server.output().contains("revalidate complete") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the boot revalidation finishes");
    assert_eq!(resource(&server), "first");
    assert_eq!(resource(&server), "first");
    assert_eq!(server.request("GET", "/counter", &[]), (200, "1".into()));
    assert_eq!(server.request("POST", "/counter", &[]), (200, "2".into()));
    assert_eq!(server.request("POST", "/counter", &[]), (200, "3".into()));
    if watched {
        assert_eq!(server.output().matches("widget-build").count(), 1);
    }
    let mut request = format!("ws://127.0.0.1:{}/", server.port)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "vite-hmr".parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    for (index, label) in ["second", "third", "fourth"].into_iter().enumerate() {
        let _ = std::fs::remove_file(&release);
        save(label);
        if watched {
            tokio::time::timeout(WAIT, async {
                while server.output().matches("widget-watch-start").count() <= index {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("watchChange starts");
            let premature =
                tokio::time::timeout(Duration::from_millis(250), next_decision(&mut socket)).await;
            assert!(
                premature.is_err(),
                "the editor heard {premature:?} while watchChange still holds the old cache\n{}",
                server.output()
            );
            std::fs::write(&release, "release").unwrap();
        }
        tokio::time::timeout(WAIT, next_decision(&mut socket))
            .await
            .expect("the editor hears the update");
        assert_eq!(resource(&server), label, "{}", server.output());
        assert_eq!(resource(&server), label, "{}", server.output());
    }
    if watched {
        assert_eq!(
            server.output().matches("widget-watch-change").count(),
            3,
            "{}",
            server.output()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_publishes_the_updated_server_source() {
    source_is_fresh_after_reload(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_waits_for_watch_change_to_clear_cached_plugin_output() {
    source_is_fresh_after_reload(true).await;
}
