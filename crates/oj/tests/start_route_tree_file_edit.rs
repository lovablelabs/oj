// SPDX-License-Identifier: MIT

//! A change to the generated route tree file itself while `oj dev` runs. The
//! router-generator plugin runs its generator for its own tree file
//! (`isFileRelevantForRouteTreeGeneration`), so under `vite dev` a hand edit
//! of `routeTree.gen.ts` is rewritten to the generator's output within a
//! moment and the server render reloads it. oj's watcher left the file alone
//! (its own writes must not loop the generator), so an edit stayed on disk,
//! the server render kept whatever module it had (the edited tree after an
//! unrelated change, the old one otherwise) and the client never saw it; an
//! edit that left the tree unparsable gave 500 on every page until a route
//! file changed. The tree is now regenerated when it reads other than the
//! generator wrote it, and the server graphs drop the module.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::time::{Duration, Instant};

use start_app::{app_from, Server};

const ROOT: &str = r#"import {
  createRootRoute,
  HeadContent,
  Outlet,
  Scripts,
} from "@tanstack/react-router";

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

const ROUTER: &str = r#"import { createRouter } from "@tanstack/react-router";
import { routeTree } from "./routeTree.gen";

export function getRouter() {
  return createRouter({ routeTree });
}
"#;

const CONFIG: &str = r#"import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [tanstackStart({ importProtection: { behavior: "error" } }), react()],
});
"#;

const PACKAGE: &str = r#"{ "name": "route-tree-file-edit", "private": true, "type": "module",
  "dependencies": {
    "@tanstack/react-router": "*", "@tanstack/react-start": "*",
    "react": "*", "react-dom": "*"
  },
  "devDependencies": { "@vitejs/plugin-react": "*", "vite": "*" } }
"#;

const TSCONFIG: &str = r#"{ "compilerOptions": {
  "jsx": "react-jsx", "module": "ESNext", "moduleResolution": "Bundler",
  "target": "ES2022", "strict": true, "skipLibCheck": true } }
"#;

fn route(route: &str, marker: &str) -> String {
    format!(
        r#"import {{ createFileRoute }} from "@tanstack/react-router";

export const Route = createFileRoute("{route}")({{ component: () => <main>{marker}</main> }});
"#
    )
}

/// A file-routed app with `/` and `/about`, booted with no plugin host.
fn routed_app(name: &str) -> Option<start_app::App> {
    app_from(
        name,
        &[
            ("package.json", PACKAGE.to_string()),
            ("tsconfig.json", TSCONFIG.to_string()),
            ("vite.config.ts", CONFIG.to_string()),
            ("src/router.tsx", ROUTER.to_string()),
            ("src/routes/__root.tsx", ROOT.to_string()),
            ("src/routes/index.tsx", route("/", "home-marker")),
            ("src/routes/about.tsx", route("/about", "about-marker")),
        ],
    )
}

fn renders(dev: &Server, path: &str, marker: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, body) = dev.request("GET", path, &[]);
        if status == 200 && body.contains(marker) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Waits for the tree's bytes to be `want` again; what it reads at the end.
fn tree_restored(tree: &Path, want: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let now = std::fs::read_to_string(tree).unwrap_or_default();
        if now == want {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(now);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `edit` applied to the generated tree, in place (an editor's or an agent's
/// write of the file, no temp file beside it): oj must write the generator's
/// tree back and the pages must render from it.
fn a_tree_edit_is_regenerated(name: &str, edit: impl Fn(&str) -> String) {
    let Some(app) = routed_app(name) else {
        return;
    };
    let root = &app.0;
    let dev = Server::oj_dev(root);
    assert!(renders(&dev, "/about", "about-marker"), "{}", dev.output());
    assert!(
        dev.logs("(none active; served natively)"),
        "a plugin host ran:\n{}",
        dev.output()
    );
    let tree = root.join("src/routeTree.gen.ts");
    let generated = std::fs::read_to_string(&tree).expect("the generated tree");
    assert!(generated.contains("path: '/about'"), "{generated}");
    // Edited once the watcher is armed; written again until the server has
    // reacted (a server answers before its watcher is armed).
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        std::fs::write(&tree, edit(&generated)).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        if std::fs::read_to_string(&tree).ok().as_deref() == Some(generated.as_str()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "oj dev left the hand-edited tree as it was:\n{}",
            dev.output()
        );
    }
    if let Err(now) = tree_restored(&tree, &generated) {
        panic!("the tree was not written back:\n{now}\n{}", dev.output());
    }
    // The server render serves the generator's tree, not the edited module.
    assert!(
        renders(&dev, "/about", "about-marker"),
        "the server render kept the edited tree\n{}",
        dev.output()
    );
    assert_eq!(
        dev.request("GET", "/about2", &[]).0,
        404,
        "the server render kept the edited tree\n{}",
        dev.output()
    );
    assert!(!dev.output().contains("panicked"), "{}", dev.output());
}

// A route's path changed by hand in the tree: Vite's generator writes the
// tree back (checked under `vite dev`: `/about2` never answers, the bytes are
// the generator's again) and the server render reloads it.
#[test]
fn a_hand_edit_of_the_generated_tree_is_written_back_and_not_served() {
    a_tree_edit_is_regenerated("tree-edit", |tree| {
        tree.replace("path: '/about'", "path: '/about2'")
    });
}

// An edit that leaves the tree unparsable: before, every page answered 500
// (`parse error in .../routeTree.gen.ts`) and restoring the bytes did not
// help until a route file changed. The generator writes the tree back and
// the pages render.
#[test]
fn an_unparsable_edit_of_the_generated_tree_recovers() {
    a_tree_edit_is_regenerated("tree-broken", |tree| {
        format!("{tree}\nexport const brokenByHand = {{\n")
    });
}
