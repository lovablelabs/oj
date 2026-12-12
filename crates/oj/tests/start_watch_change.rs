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

/// The widget app of [`source_is_fresh_after_reload`] with its own plugin:
/// `plugin` is the object literal's body, `spec` what the server imports.
fn widget_app(name: &str, plugin: &str, spec: &str) -> Option<start_app::App> {
    app_from(
        name,
        &[
            ("package.json", r#"{"private":true,"type":"module","dependencies":{"@tanstack/react-start":"*","@tanstack/react-router":"*","react":"*","react-dom":"*"}}"#.into()),
            ("src/router.tsx", "import { createRouter } from '@tanstack/react-router'; import { Route } from './routes/__root'; export function getRouter() { return createRouter({ routeTree: Route }); }".into()),
            ("src/routes/__root.tsx", "import { createRootRoute } from '@tanstack/react-router'; export const Route = createRootRoute();".into()),
            ("src/client-entry.ts", "export {};".into()),
            ("src/generated.ts", "export default 'uncompiled';".into()),
            ("vite.config.ts", format!(r#"
import {{ defineConfig }} from "vite";
import {{ tanstackStart }} from "@tanstack/react-start/plugin/vite";
import {{ readFile }} from "node:fs/promises";
import {{ basename, resolve }} from "node:path";
const builds = new Map();
export default defineConfig({{ plugins: [{{
{plugin}
}}, tanstackStart({{ server: {{ entry: "ssr-entry" }}, client: {{ entry: "client-entry" }} }})] }});
"#)),
            ("src/ssr-entry.ts", format!(r#"
export default {{ async fetch(request) {{
  if (new URL(request.url).pathname === '/') return new Response('ready');
  const rpc = await request.json();
  const {{ default: html }} = await import({});
  return Response.json({{ jsonrpc: '2.0', id: rpc.id, result: {{ contents: [{{ uri: rpc.params.uri, mimeType: 'text/html', text: html }}] }} }});
}} }};
"#, serde_json::to_string(spec).unwrap())),
        ],
    )
}

async fn booted(server: &Server) {
    tokio::time::timeout(WAIT, async {
        while !server.output().contains("revalidate complete") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the boot revalidation finishes");
}

async fn editor_socket(server: &Server) -> Socket {
    let mut request = format!("ws://127.0.0.1:{}/", server.port)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "vite-hmr".parse().unwrap());
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

async fn logged(server: &Server, needle: &str, times: usize) {
    tokio::time::timeout(WAIT, async {
        while server.output().matches(needle).count() < times {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{needle} was not logged {times} times\n{}", server.output()));
}

// A `watchChange` that rejects is logged and the change goes on (Vite logs
// the rejection and drops that change's HMR; oj's `run_watch_change` logs it
// per hook): the reload still publishes, and the plugin's cache, cleared
// before the throw, is not served again.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejecting_watch_change_does_not_hold_the_reload() {
    let Some(app) = widget_app(
        "post-throwing-watch-change",
        r#"
  name: "throwing-widget",
  async load(id) {
    if (!id.endsWith("?view")) return null;
    const file = resolve("src/label.txt");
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
    if (changed !== resolve("src/label.txt")) return;
    builds.clear();
    console.log("widget-watch-change");
    throw new Error("widget-watch-failed");
  },"#,
        "./generated.ts?view",
    ) else {
        return;
    };
    let file = app.0.join("src/label.txt");
    std::fs::write(&file, "first").unwrap();
    let server = Server::oj_dev_with(&app.0, &[("DEBUG", "oj:boot")]);
    booted(&server).await;
    assert_eq!(resource(&server), "first");
    let mut socket = editor_socket(&server).await;
    for (index, label) in ["second", "third"].into_iter().enumerate() {
        std::fs::write(&file, label).unwrap();
        tokio::time::timeout(WAIT, next_decision(&mut socket))
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "no update after a rejecting watchChange\n{}",
                    server.output()
                )
            });
        assert_eq!(resource(&server), label, "{}", server.output());
        logged(&server, "widget-watch-change", index + 1).await;
    }
    let output = server.output();
    assert!(
        output.contains("watchChange failed for") && output.contains("widget-watch-failed"),
        "the rejection was not reported\n{output}"
    );
    assert_eq!(output.matches("widget-build").count(), 3, "{output}");
}

// Two files saved together are one batch with one `watchChange` each, run
// concurrently (Vite awaits `Promise.all` over the hooks of a change before
// its HMR): the reload waits for the last hook of the batch, not the first.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_of_two_changes_waits_for_every_watch_change() {
    let Some(app) = widget_app(
        "post-two-watch-changes",
        r#"
  name: "two-file-widget",
  async load(id) {
    if (!id.endsWith("?view")) return null;
    let pending = builds.get(id);
    if (!pending) {
      console.log("widget-build");
      pending = Promise.all([readFile(resolve("src/label-a.txt"), "utf8"), readFile(resolve("src/label-b.txt"), "utf8")]).then((parts) => parts.join("+"));
      builds.set(id, pending);
    }
    const html = await pending;
    this.addWatchFile(resolve("src/label-a.txt"));
    this.addWatchFile(resolve("src/label-b.txt"));
    return "export default " + JSON.stringify(html);
  },
  async watchChange(changed) {
    const name = basename(changed, ".txt");
    if (name !== "label-a" && name !== "label-b") return;
    console.log("widget-watch-start:" + name);
    const release = resolve(".git/watch-release-" + name);
    while (await readFile(release, "utf8").catch(() => null) !== "release") {
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    builds.clear();
    console.log("widget-watch-change:" + name);
  },"#,
        "./generated.ts?view",
    ) else {
        return;
    };
    let root = &app.0;
    std::fs::write(root.join("src/label-a.txt"), "a1").unwrap();
    std::fs::write(root.join("src/label-b.txt"), "b1").unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let server = Server::oj_dev_with(root, &[("DEBUG", "oj:boot")]);
    booted(&server).await;
    assert_eq!(resource(&server), "a1+b1");
    let mut socket = editor_socket(&server).await;
    std::fs::write(root.join("src/label-a.txt"), "a2").unwrap();
    std::fs::write(root.join("src/label-b.txt"), "b2").unwrap();
    logged(&server, "widget-watch-start:label-a", 1).await;
    logged(&server, "widget-watch-start:label-b", 1).await;
    std::fs::write(root.join(".git/watch-release-label-a"), "release").unwrap();
    logged(&server, "widget-watch-change:label-a", 1).await;
    let premature =
        tokio::time::timeout(Duration::from_millis(250), next_decision(&mut socket)).await;
    assert!(
        premature.is_err(),
        "the editor heard {premature:?} with label-b's watchChange still held\n{}",
        server.output()
    );
    std::fs::write(root.join(".git/watch-release-label-b"), "release").unwrap();
    tokio::time::timeout(WAIT, next_decision(&mut socket))
        .await
        .expect("the editor hears the update");
    assert_eq!(resource(&server), "a2+b2", "{}", server.output());
    assert_eq!(
        server.output().matches("widget-build").count(),
        2,
        "{}",
        server.output()
    );
}

const ROOT_ROUTE: &str = r#"import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";

export const Route = createRootRoute({
  component: () => (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <Outlet />
        <Scripts />
      </body>
    </html>
  ),
});
"#;

const INDEX_ROUTE: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/")({
  component: () => <p id="home">home page</p>,
});
"#;

/// The fixture app on file routes alone: a root, a home, the generated tree.
fn file_routed(name: &str) -> Option<start_app::App> {
    let app = start_app::app(name)?;
    let root = &app.0;
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(routes.join("__root.tsx"), ROOT_ROUTE).unwrap();
    std::fs::write(routes.join("index.tsx"), INDEX_ROUTE).unwrap();
    std::fs::write(root.join("src/routeTree.ts"), "export {};\n").unwrap();
    // A plugin that logs every watchChange with its event, as a plugin sees
    // a rename: chokidar reports it to Vite as unlink + add.
    let config = root.join("vite.config.ts");
    let source = std::fs::read_to_string(&config).unwrap();
    let source = source.replacen("  plugins: [\n", "  plugins: [\n    watchLogPlugin(),\n", 1);
    std::fs::write(
        &config,
        format!(
            "{source}\nfunction watchLogPlugin() {{\n  return {{\n    name: \"watch-log\",\n    watchChange(id, change) {{\n      console.log(\"watch-change:\" + change.event + \":\" + id);\n    }},\n  }};\n}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/router.tsx"),
        "import { createRouter } from \"@tanstack/react-router\";\nimport { routeTree } from \"./routeTree.gen\";\n\nexport function getRouter() {\n  return createRouter({ routeTree });\n}\n",
    )
    .unwrap();
    Some(app)
}

const EXTRA_ROUTE: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/extra")({
  component: () => <p id="extra">extra page</p>,
});
"#;

async fn route_answers(server: &Server, status: u16, body_has: &str) {
    tokio::time::timeout(WAIT, async {
        loop {
            let (got, body) = server.request("GET", "/extra", &[]);
            if got == status && body.contains(body_has) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "/extra never answered {status} with {body_has:?}\n{}",
            server.output()
        )
    });
}

// A route file renamed into `src/routes` reaches the Start watcher through the
// settled feed as a create (chokidar's `add`), so the tree gains the route;
// removed, it reaches it as a delete and the tree loses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_route_renamed_into_the_routes_directory_is_added_and_its_removal_drops_it() {
    let Some(app) = file_routed("renamed-route-settled") else {
        return;
    };
    let root = &app.0;
    let server = Server::oj_dev_with(root, &[("DEBUG", "oj:boot")]);
    booted(&server).await;
    route_answers(&server, 404, "").await;
    std::fs::create_dir_all(root.join("src/staged")).unwrap();
    std::fs::write(root.join("src/staged/extra.tsx"), EXTRA_ROUTE).unwrap();
    std::fs::rename(
        root.join("src/staged/extra.tsx"),
        root.join("src/routes/extra.tsx"),
    )
    .unwrap();
    route_answers(&server, 200, "extra page").await;
    let target = root.join("src/routes/extra.tsx");
    logged(
        &server,
        &format!("watch-change:create:{}", target.display()),
        1,
    )
    .await;
    std::fs::remove_file(&target).unwrap();
    route_answers(&server, 404, "").await;
    logged(
        &server,
        &format!("watch-change:delete:{}", target.display()),
        1,
    )
    .await;
    let output = server.output();
    assert!(
        !output.contains(&format!("watch-change:update:{}", target.display())),
        "the renamed route reached a plugin as an update\n{output}"
    );
}
