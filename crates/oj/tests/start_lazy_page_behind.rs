// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! What the dev server sends for an open page's `import()` when the page is
//! behind the bundle: its document is from before a rebuild whose reload
//! the editor's gate holds, or it lacks a hot change the gate holds (or one
//! its socket missed). The bundler leaves out of an answer the modules its
//! newest output evaluates as it loads, for a page that loaded that output.
//! A page behind it did not: a module the held edit made part of the entry
//! is one it never ran, and an answer without it fails on the page with
//! `No factory registered for module`. Under Vite the page's `import()` is
//! a request for the module, and each of its imports another, whatever the
//! page loaded before.
//!
//! The requests here are a page's own, made by hand: a runtime id that
//! starts with the bundler's tag (as every page of its bundles has), the
//! document's stamp (`g`) and the hot changes the page has (`h`).

#[path = "../../oj_server/tests/dev/browser.rs"]
#[allow(dead_code)]
mod browser;
#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::time::Duration;

use start_app::{app, Server, WAIT};

const GATE: &[(&str, &str)] = &[("OJ_HMR_GATE", "1"), ("OJ_HMR_FULL_RELOAD", "false")];
const ROOT: &str = "src/routes/__root.tsx";
/// What only the shared component's module holds.
const BUTTON_CODE: &str = "button:";

/// The layout; with `button`, importing the shared component.
fn root(button: bool) -> String {
    let (import, shown) = if button {
        (
            "import { Button } from \"../components/button\";\n",
            "<span id=\"layout\"><Button label=\"layout\" /></span>",
        )
    } else {
        ("", "")
    };
    format!(
        r#"import {{ createRootRoute, HeadContent, Link, Outlet, Scripts }} from "@tanstack/react-router";
import {{ useEffect }} from "react";
{import}
export const Route = createRootRoute({{
  head: () => ({{ meta: [{{ title: "pages behind" }}] }}),
  component: RootComponent,
}});

function RootComponent() {{
  useEffect(() => {{
    (self as {{ __ojHydrated?: boolean }}).__ojHydrated = true;
  }}, []);
  return (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <Link to="/about" id="to-about">about</Link>
        {shown}
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}}
"#
    )
}

const ROUTER: &str = r#"import { createRouter } from "@tanstack/react-router";
import { routeTree } from "./routeTree.gen";

export function getRouter() {
  return createRouter({ routeTree });
}
"#;

const INDEX: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/")({
  component: () => <p id="home">home</p>,
});
"#;

/// The lazy route, the only importer of the shared component at first.
const ABOUT: &str = r#"import { createFileRoute } from "@tanstack/react-router";
import { Button } from "../components/button";

export const Route = createFileRoute("/about")({
  component: AboutPage,
});

function AboutPage() {
  return <p id="about"><Button label="about" /></p>;
}
"#;

const BUTTON: &str = r#"export function Button({ label }: { label: string }) {
  return <button className="shared">{"button:" + label}</button>;
}
"#;

fn write(root: &Path, rel: &str, source: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, source).unwrap();
}

fn behind_app(name: &str) -> Option<start_app::App> {
    let app = app(name)?;
    let dir = &app.0;
    std::fs::remove_dir_all(dir.join("src/routes")).unwrap();
    write(dir, ROOT, &root(false));
    write(dir, "src/routes/index.tsx", INDEX);
    write(dir, "src/routes/about.tsx", ABOUT);
    write(dir, "src/components/button.tsx", BUTTON);
    write(dir, "src/routeTree.ts", "export {};\n");
    write(dir, "src/router.tsx", ROUTER);
    Some(app)
}

fn until(dev: &Server, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + WAIT;
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what}\n{}",
            dev.output()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The stamp and the hot changes of a document rendered now, as its
/// live-reload script's url carries them.
fn document(dev: &Server) -> (String, u64) {
    let (status, html) = dev.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}");
    let query = html
        .split_once("/@oj-start/live-reload.js?")
        .expect("the document loads the live-reload client")
        .1;
    let query = &query[..query.find('"').unwrap()];
    let value = |key: &str| {
        query
            .split("&amp;")
            .find_map(|pair| pair.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in {query}"))
            .to_string()
    };
    (value("g="), value("h=").parse().unwrap())
}

/// The bundler's tag, as the client entry's first import names it.
fn engine_tag(dev: &Server) -> String {
    let (_, entry) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    entry
        .split_once("/@oj-start/engine.js?t=")
        .expect("the client entry imports its engine's tag")
        .1
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect()
}

/// The proxy id the entry asks the dev server for, for the lazy route's
/// component.
fn about_proxy(dev: &Server) -> String {
    let module = "src/routes/about.tsx?tsr-split=component";
    let (_, entry) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    let end = entry
        .find(&format!("{module}?rolldown-lazy=1\""))
        .unwrap_or_else(|| panic!("the entry asks for no {module}"))
        + module.len()
        + "?rolldown-lazy=1".len();
    let start = entry[..end].rfind('"').unwrap() + 1;
    entry[start..end].to_string()
}

fn encoded(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The code the page `client` would run for its `import()` of the lazy
/// route, given the document stamp and the hot changes it names: the
/// answer, or the chunk the answer tells the page to take during a hold.
fn route_code(dev: &Server, proxy: &str, client: &str, stamp: &str, has: u64) -> String {
    code_at(
        dev,
        &format!(
            "/@oj-start/hmr/lazy?id={}&clientId={client}&n=1&g={stamp}&h={has}",
            encoded(proxy)
        ),
    )
}

/// The same for a request made before the page knew its stamps (its bundle
/// imported before the live-reload client, the document's last tag, ran):
/// it names neither.
fn route_code_unnamed(dev: &Server, proxy: &str, client: &str) -> String {
    code_at(
        dev,
        &format!(
            "/@oj-start/hmr/lazy?id={}&clientId={client}&n=1",
            encoded(proxy)
        ),
    )
}

fn code_at(dev: &Server, url: &str) -> String {
    let (status, body) = dev.request("GET", url, &[]);
    assert_eq!(status, 200, "{url}: {body}");
    let Some(at) = body.find("ojLazyWhileHeld(") else {
        return body;
    };
    // `ojLazyWhileHeld(<held ids>, "<chunk url>", <proxy>)`.
    let args = &body[at..];
    let from = args
        .find("], \"")
        .or_else(|| args.find("],\""))
        .expect("a kept chunk's url");
    let rest = &args[from..];
    let start = rest.find('"').unwrap() + 1;
    let end = start + rest[start..].find('"').unwrap();
    let (status, chunk) = dev.request("GET", &rest[start..end], &[]);
    assert_eq!(status, 200, "{}: {chunk}", &rest[start..end]);
    chunk
}

/// Asks, each time as a page the bundler has not heard of, until the answer
/// for a page that loaded the newest output leaves the component out: the
/// bundler's record of what that output evaluates has the held edit.
fn until_the_newest_output_has_the_button(dev: &Server, proxy: &str, tag: &str) {
    let mut n = 0;
    until(
        dev,
        "the bundler never took the component for part of the entry",
        || {
            n += 1;
            let (stamp, has) = document(dev);
            !route_code(dev, proxy, &format!("{tag}.current{n}"), &stamp, has).contains(BUTTON_CODE)
        },
    );
}

/// The editor's gate holds an edit that makes the layout import the shared
/// component, with no page open: the edit is a rebuild, its reload held. A
/// page whose document is from before it asks for the route that imports
/// the component and gets the component too; a page that loaded the new
/// bundle does not need it again.
#[test]
fn a_page_owed_a_held_reload_is_sent_what_the_rebuild_made_part_of_the_entry() {
    let Some(app) = behind_app("behind-held-reload") else {
        return;
    };
    let dir = app.0.clone();
    let dev = Server::oj_dev_with(&dir, GATE);
    let (before, has) = document(&dev);
    let tag = engine_tag(&dev);
    let proxy = about_proxy(&dev);

    write(&dir, ROOT, &root(true));
    until(&dev, "the held edit never rebuilt the bundle", || {
        dev.output().contains("reload held for the editor's flush")
    });
    until_the_newest_output_has_the_button(&dev, &proxy, &tag);

    let code = route_code(&dev, &proxy, &format!("{tag}.before"), &before, has);
    assert!(
        code.contains(BUTTON_CODE),
        "the page from before the rebuild got the route without the component:\n{code}"
    );
}

/// The same with a page open, so the edit is a hot update, parked by the
/// gate: nothing reloads, and the pages' documents stay current. A page
/// that lacks the parked change (it names the hot changes it has) and is
/// not known to the bundler (its socket is down, or its proxy passes none)
/// gets the component with the route.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_behind_a_held_hot_change_is_sent_what_the_change_made_part_of_the_entry() {
    let Some(app) = behind_app("behind-held-hot-change") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dir = app.0.clone();
    let dev = Server::oj_dev_with(&dir, GATE);
    let (stamp, before) = document(&dev);
    let tag = engine_tag(&dev);
    let proxy = about_proxy(&dev);
    // An open page: with one, the edit goes out as a hot update.
    let page = browser::Page::open(&dev.url("/")).await;
    page.wait_for(
        "self.__ojHydrated === true && (() => { const bus = globalThis.__ojStartHmr; return !!(bus && bus.runtime && bus.send && bus.send({ type: 'oj:client', id: bus.runtime.clientId })); })()",
        WAIT,
    )
    .await;

    write(&dir, ROOT, &root(true));
    until(&dev, "the held edit never made a hot update", || {
        dev.output().contains("oj start: hot updated")
    });
    let (after_stamp, after) = document(&dev);
    assert_eq!(after_stamp, stamp, "a hot update owes the pages no reload");
    assert!(
        after > before,
        "the hot change is counted: {before} -> {after}"
    );
    until_the_newest_output_has_the_button(&dev, &proxy, &tag);

    let code = route_code(&dev, &proxy, &format!("{tag}.behind"), &stamp, before);
    assert!(
        code.contains(BUTTON_CODE),
        "the page behind the held change got the route without the component:\n{code}"
    );
    // The open page loaded the bundler's output, and said so as its socket
    // opened: what the bundler froze for it then is still what it has. Behind
    // the held change, it is sent the component, and not again the modules
    // of the entry it loaded (a page that holds nothing is sent those too).
    let open_page = page
        .eval::<String>("globalThis.__rolldown_runtime__.clientId")
        .await;
    let loaded = route_code(&dev, &proxy, &open_page, &stamp, before);
    assert!(
        loaded.contains(BUTTON_CODE),
        "the open page behind the held change got the route without the component:\n{loaded}"
    );
    assert!(
        loaded.len() < code.len(),
        "the open page was sent the entry it loaded again: {} bytes, {} for a page that holds nothing",
        loaded.len(),
        code.len()
    );
    // A page whose first request named no stamp (it asked before it knew
    // them) was answered as one that loaded the newest output, with no way
    // to tell. Its next request names them, and is answered as the page
    // behind the change that it is.
    let early = format!("{tag}.early");
    let unnamed = route_code_unnamed(&dev, &proxy, &early);
    assert!(
        !unnamed.contains(BUTTON_CODE),
        "a request that names no stamp is answered as a current page's:\n{unnamed}"
    );
    let named = route_code(&dev, &proxy, &early, &stamp, before);
    assert!(
        named.contains(BUTTON_CODE),
        "the page that asked before it knew its stamps got the route without the component once it named them:\n{named}"
    );
    // The open page's own request names the changes it has.
    let asked = page
        .eval::<String>("globalThis.__rolldown_runtime__.lazyChunkUrl('x')")
        .await;
    assert!(
        asked.contains(&format!("&h={before}")),
        "the page's request names its hot changes: {asked}"
    );
    page.close().await;
}

/// What a page's socket said, until a frame `done` accepts or `within` is
/// over.
async fn frames_until(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    within: Duration,
    done: impl Fn(&serde_json::Value) -> bool,
) -> Vec<serde_json::Value> {
    use futures_util::StreamExt;
    let mut said = Vec::new();
    let read = async {
        while let Some(Ok(message)) = socket.next().await {
            let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                continue;
            };
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let last = done(&frame);
            said.push(frame);
            if last {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(within, read).await;
    said
}

/// A page that runs the bundler's bundle but that the bundler cannot take
/// for one that loaded its newest output (here its document's stamp is from
/// before a rebuild, as a document a service worker keeps serving is): it
/// is sent every module its first `import()` needs, and from then on it is
/// a page like any other. A second `import()` is not sent the same modules
/// again, and an edit reaches it as a hot update, where it used to be left
/// out of every update and reloaded for each.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_the_bundler_takes_to_hold_nothing_is_sent_each_module_once_and_patched_in_place() {
    use futures_util::SinkExt;
    let Some(app) = behind_app("behind-then-known") else {
        return;
    };
    let dir = app.0.clone();
    let dev = Server::oj_dev(&dir);
    let (before, _) = document(&dev);
    let tag = engine_tag(&dev);
    let proxy = about_proxy(&dev);

    // A rebuild with no page open: documents from before it are owed a
    // reload from here on.
    write(&dir, ROOT, &root(true));
    until(&dev, "the edit never rebuilt the bundle", || {
        dev.output().contains("oj start: rebuilt")
    });
    until_the_newest_output_has_the_button(&dev, &proxy, &tag);
    let (_, has) = document(&dev);

    // The page: this bundler's tag, the old document's stamp.
    let id = format!("{tag}.stale");
    let url = format!(
        "ws://127.0.0.1:{}/@oj-start/hmr?g={before}&h={has}",
        dev.port
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.expect("dial");
    let hello = serde_json::json!({ "type": "oj:client", "id": id }).to_string();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(hello.into()))
        .await
        .unwrap();

    let first = route_code(&dev, &proxy, &id, &before, has);
    assert!(
        first.contains(BUTTON_CODE),
        "the page got the route without the component:\n{first}"
    );
    // The page ran the answer and says so, as the answer's last statement
    // has it do.
    let delivered = first
        .rsplit_once("payloadDelivered(\"")
        .expect("the answer reports its delivery")
        .1;
    let delivered = &delivered[..delivered.find('"').unwrap()];
    let ack = serde_json::json!({ "type": "oj:delivered", "filename": delivered }).to_string();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(ack.into()))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let again = route_code(&dev, &proxy, &id, &before, has);
        if !again.contains(BUTTON_CODE) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the page was sent the component again after it reported it:\n{again}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // What the socket said so far, the reload its stale stamp was owed as
    // it connected included.
    frames_until(&mut socket, Duration::from_secs(2), |_| false).await;

    // An edit of the component: a hot update for this page, which the
    // change's end names among the pages it reached, and no reload.
    write(
        &dir,
        "src/components/button.tsx",
        &BUTTON.replace("button:", "button edited:"),
    );
    let said = frames_until(&mut socket, Duration::from_secs(60), |frame| {
        frame["type"] == "oj:change"
            && frame["clients"]
                .as_array()
                .is_some_and(|clients| clients.iter().any(|c| c == id.as_str()))
    })
    .await;
    let patched = said.iter().any(|frame| {
        frame["type"] == "oj:hmr"
            && frame["changedIds"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|i| i == "src/components/button.tsx"))
    });
    let reached = said
        .last()
        .is_some_and(|frame| frame["type"] == "oj:change");
    let reloaded = said.iter().any(|frame| frame["type"] == "oj:behind");
    assert!(
        patched && reached && !reloaded,
        "the edit did not reach the page as a hot update: {said:?}\n{}",
        dev.output()
            .lines()
            .filter(|l| l.contains("oj start:"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// The bundler's account of a page (what its bundle evaluates as it loads,
/// and what it was sent since) is what a page that loaded the newest output
/// and applied every patch holds, and a page can be behind it: a hot update
/// it never got, a change that moved a module from a lazy chunk into the
/// entry's graph, an account made anew after a change. Its `import()` is
/// then answered without a module it has no factory for, and the module
/// fails on the page with `No factory registered for module`. The page is
/// the one that knows what it holds (under Vite each import a module runs
/// is a request the server answers from the file): it asks again naming the
/// modules it lacks, and is sent them whatever the bundler took it to hold.
#[test]
fn a_page_that_names_the_modules_it_lacks_is_sent_them_whatever_the_bundler_took_it_to_hold() {
    let Some(app) = behind_app("lacks-named") else {
        return;
    };
    let dir = app.0.clone();
    let dev = Server::oj_dev_with(&dir, GATE);
    let tag = engine_tag(&dev);
    let proxy = about_proxy(&dev);

    write(&dir, ROOT, &root(true));
    until(&dev, "the held edit never rebuilt the bundle", || {
        dev.output().contains("reload held for the editor's flush")
    });
    until_the_newest_output_has_the_button(&dev, &proxy, &tag);

    // A page the bundler takes for one that loaded the newest output: the
    // component is left out of the route's chunk, as a module it holds.
    let (stamp, has) = document(&dev);
    let current = format!("{tag}.current");
    let without = route_code(&dev, &proxy, &current, &stamp, has);
    assert!(
        !without.contains(BUTTON_CODE),
        "a current page's answer carries the component it is taken to hold:\n{without}"
    );
    // The page has no factory for it, and says so: the component comes.
    let with = code_at(
        &dev,
        &format!(
            "/@oj-start/hmr/lazy?id={}&clientId={current}&n=2&g={stamp}&h={has}&lacks={}",
            encoded(&proxy),
            encoded("src/components/button.tsx")
        ),
    );
    assert!(
        with.contains(BUTTON_CODE),
        "the page that named the component it lacks got the route without it:\n{with}"
    );
    assert!(
        dev.output().contains(
            "a page lacks a module the bundler took it to hold (src/components/button.tsx)"
        ),
        "the dev server does not say that the page lacked a module:\n{}",
        dev.output()
    );
}

/// A page's bundle imports by a boundary id the engine's graph has not: the
/// graph lost it (an `import()` an edit removed, then a full build) and the
/// page kept asking by the old id. Under Vite the `import()` names the
/// module's file, which the server still has. Here the answer was a 404,
/// which the import rejected with, and the app showed its error screen
/// until someone reloaded the tab: the answer now reloads the page onto the
/// current bundle, through the runtime's missing-factory guard, which
/// reloads once. For a boundary of a file in the app, and of a file of an
/// installed package, wherever the app's `node_modules` is (the fixture's
/// is a link to one outside the app, as a sandbox's is).
#[test]
fn an_import_of_a_boundary_the_bundle_no_longer_has_reloads_the_page() {
    let Some(app) = behind_app("boundary-gone") else {
        return;
    };
    let dir = app.0.clone();
    let dev = Server::oj_dev_with(&dir, GATE);
    let tag = engine_tag(&dev);
    // Asked of the engine: the first edit starts it.
    write(&dir, ROOT, &root(true));
    until(&dev, "the held edit never rebuilt the bundle", || {
        dev.output().contains("reload held for the editor's flush")
    });
    let (stamp, has) = document(&dev);
    // A file of the app that is no boundary of the graph, and a file of an
    // installed package that is none.
    let in_app = about_proxy(&dev).replace("routes/about.tsx", "components/button.tsx");
    let installed = format!(
        "{}/node_modules/react/index.js?rolldown-lazy=1",
        dir.display()
    );
    for (proxy, named) in [
        (in_app, "components/button.tsx?tsr-split=component\")"),
        (installed, "node_modules/react/index.js\")"),
    ] {
        let (status, body) = dev.request(
            "GET",
            &format!(
                "/@oj-start/hmr/lazy?id={}&clientId={tag}.gone&n=1&g={stamp}&h={has}",
                encoded(&proxy)
            ),
            &[],
        );
        assert_eq!(status, 200, "{proxy}: {body}");
        assert!(
            body.contains(".hmr?.missingFactory(__oj_runtime.lazyTargets?.get(")
                && body.contains(named),
            "the import of a boundary the graph has not does not reload the page:\n{body}"
        );
        assert!(
            body.contains("throw new Error("),
            "a page not reloaded for it (reloaded for it just before) gets no rejection:\n{body}"
        );
    }
}

/// Only a boundary of a file in the app reloads the page: an id that names
/// no file (a route deleted with its file, or an id no bundle of the app
/// ever held) is a 404 the import rejects with, as before, and a file
/// outside the app never reloads a page (see `start_hot_lazy_import`).
#[test]
fn an_import_of_a_boundary_of_no_file_in_the_app_is_not_answered() {
    let Some(app) = behind_app("boundary-no-file") else {
        return;
    };
    let dir = app.0.clone();
    let dev = Server::oj_dev_with(&dir, GATE);
    let tag = engine_tag(&dev);
    write(&dir, ROOT, &root(true));
    until(&dev, "the held edit never rebuilt the bundle", || {
        dev.output().contains("reload held for the editor's flush")
    });
    let (stamp, has) = document(&dev);
    for proxy in [
        about_proxy(&dev).replace("about.tsx", "gone.tsx"),
        "/etc/passwd?rolldown-lazy=1".to_string(),
        // A file that is there, named through `node_modules`.
        "node_modules/../../../../../../../../../../etc/passwd?rolldown-lazy=1".to_string(),
        format!(
            "{}/node_modules/../../../../../../../../../../etc/passwd?rolldown-lazy=1",
            dir.display()
        ),
    ] {
        let (status, body) = dev.request(
            "GET",
            &format!(
                "/@oj-start/hmr/lazy?id={}&clientId={tag}.nofile&n=1&g={stamp}&h={has}",
                encoded(&proxy)
            ),
            &[],
        );
        assert_eq!(status, 404, "{proxy}: {body}");
    }
}

/// The shared component importing a helper of its own, which only it
/// imports; the helper's code is marked.
const BUTTON_WITH_LABEL: &str = r#"import { LABEL } from "./label";

export function Button({ label }: { label: string }) {
  return <button className="shared">{"button:" + label}<i>{LABEL}</i></button>;
}
"#;
const LABEL: &str = "export const LABEL = \"label:\";\n";
/// What only the helper's module holds.
const LABEL_CODE: &str = "\"label:\"";

/// A module the page named has a row in its graph only once it came, so
/// what that module imports and the page also lacks is named in turn: the
/// next request names it, and the answer brings it. Only the named modules
/// leave the bundler's account of the page: the first answer brings the
/// component and not its helper, the second the helper. What was named
/// stays out of the account until a delivery is acked, so a request that
/// names nothing is answered with both still (the `held` re-ask names
/// nothing, and must not lose them).
#[test]
fn the_modules_a_named_module_imports_are_named_in_turn_and_sent() {
    let Some(app) = behind_app("lacks-chained") else {
        return;
    };
    let dir = app.0.clone();
    write(&dir, "src/components/button.tsx", BUTTON_WITH_LABEL);
    write(&dir, "src/components/label.ts", LABEL);
    let dev = Server::oj_dev_with(&dir, GATE);
    let tag = engine_tag(&dev);
    let proxy = about_proxy(&dev);

    write(&dir, ROOT, &root(true));
    until(&dev, "the held edit never rebuilt the bundle", || {
        dev.output().contains("reload held for the editor's flush")
    });
    until_the_newest_output_has_the_button(&dev, &proxy, &tag);

    let (stamp, has) = document(&dev);
    let current = format!("{tag}.current");
    let without = route_code(&dev, &proxy, &current, &stamp, has);
    assert!(
        !without.contains(BUTTON_CODE) && !without.contains(LABEL_CODE),
        "a current page's answer carries what it is taken to hold:\n{without}"
    );
    let ask = |n: u32, lacks: &str| {
        code_at(
            &dev,
            &format!(
                "/@oj-start/hmr/lazy?id={}&clientId={current}&n={n}&g={stamp}&h={has}&lacks={}",
                encoded(&proxy),
                encoded(lacks)
            ),
        )
    };
    let component = ask(2, "src/components/button.tsx");
    assert!(
        component.contains(BUTTON_CODE),
        "the page that named the component did not get it:\n{component}"
    );
    assert!(
        !component.contains(LABEL_CODE),
        "the helper came unnamed: more than the named modules left the account:\n{component}"
    );
    let helper = ask(3, "src/components/label.ts");
    assert!(
        helper.contains(LABEL_CODE),
        "the page that named the helper in turn did not get it:\n{helper}"
    );
    let unnamed = route_code(&dev, &proxy, &current, &stamp, has);
    assert!(
        unnamed.contains(BUTTON_CODE) && unnamed.contains(LABEL_CODE),
        "what the page named was taken for held again before a delivery was acked:\n{unnamed}"
    );
}
