// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The config package's `defineConfig()` (e2e/fixtures/start-config-package)
//! lists TanStack Devtools' source-tags plugin in development: `oj dev` with
//! no `--source-tags` flag tags the page by what the config says (the Rust
//! reader's fact, or the engine's), leaves a file that uses react-three-fiber
//! alone as the package's ignore does, and tags nothing in another mode,
//! where the plugin does not apply (the reader declines, the engine reads a
//! config without it). The parity test compares the two readers' JSON; this
//! is the serve those facts drive. Skips without the fixture's install
//! (`npm ci --prefix e2e/fixtures/start-config-package`) unless
//! `OJ_REQUIRE_FIXTURES` is set.

#[allow(dead_code)]
mod start_app;

use std::path::{Path, PathBuf};

use start_app::Server;

/// A private copy of the fixture's sources sharing its installed
/// `node_modules`; None (after saying why) when it is not installed.
fn config_package_app(name: &str) -> Option<PathBuf> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-config-package")
        .canonicalize()
        .unwrap();
    if !fixture.join("node_modules/vite").is_dir() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-config-package fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-config-package");
        return None;
    }
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "oj-start-config-package-tags-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().flatten() {
            if matches!(
                entry.file_name().to_str(),
                Some("node_modules" | "dist" | ".oj-cache" | ".tanstack")
            ) {
                continue;
            }
            let path = entry.path();
            let target = to.join(entry.file_name());
            if path.is_dir() {
                copy(&path, &target);
            } else {
                std::fs::copy(&path, &target).unwrap();
            }
        }
    }
    copy(&fixture, &root);
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    Some(root)
}

/// The first tag of `file` in `text`: its line and column.
fn first_tag(text: &str, file: &str) -> Option<(usize, usize)> {
    let needle = format!("data-tsd-source=\"{file}:");
    let at = text.find(&needle)? + needle.len();
    let rest = &text[at..];
    let end = rest.find('"')?;
    let (line, column) = rest[..end].split_once(':')?;
    Some((line.parse().ok()?, column.parse().ok()?))
}

/// A route that uses react-three-fiber by one of its intrinsic elements (the
/// package is not installed; the package's ignore reads the file's text, as
/// oj's rule does).
const SCENE_ROUTE: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/scene")({
  component: Scene,
});

function Scene() {
  return <section id="scene"><mesh /></section>;
}
"#;

#[test]
fn the_packages_plugin_tags_the_page_with_no_flag_and_its_react_three_ignore_holds() {
    let Some(root) = config_package_app("plugin") else {
        return;
    };
    std::fs::write(root.join("src/routes/scene.tsx"), SCENE_ROUTE).unwrap();
    let server = Server::oj_dev(&root);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    let (line, column) = first_tag(&html, "/src/routes/index.tsx").unwrap_or_else(|| {
        panic!(
            "the config's plugin tags the page, with no flag:\n{html}\n{}",
            server.output()
        )
    });
    let source = std::fs::read_to_string(root.join("src/routes/index.tsx")).unwrap();
    let at: String = source
        .lines()
        .nth(line - 1)
        .unwrap_or_default()
        .chars()
        .skip(column - 1)
        .take(6)
        .collect();
    assert!(
        at.starts_with('<'),
        "the tag names the element's `<` ({line}:{column}): {at:?}"
    );
    assert!(
        html.contains("data-tsd-source=\"/src/routes/__root.tsx:"),
        "the root route's elements too:\n{html}"
    );

    let (status, scene) = server.request("GET", "/scene", &[]);
    assert_eq!(status, 200, "{scene}\n{}", server.output());
    assert!(scene.contains("id=\"scene\""), "{scene}");
    assert!(
        !scene.contains("data-tsd-source=\"/src/routes/scene.tsx:"),
        "a react-three file is left alone, as the package's ignore leaves it:\n{scene}"
    );
    assert!(
        scene.contains("data-tsd-source=\"/src/routes/__root.tsx:"),
        "while the root route around it is tagged:\n{scene}"
    );
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// In another mode the plugin does not apply (`config.mode === "development"`):
/// the reader declines a production serve, the engine evaluates a config
/// without the plugin, and nothing is tagged.
#[test]
fn a_serve_in_another_mode_has_no_plugin_to_tag_for() {
    let Some(root) = config_package_app("mode") else {
        return;
    };
    let server = Server::oj_dev_with_args(&root, &["--mode", "production"], &[]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(html.contains("fixture-home"), "the page rendered:\n{html}");
    assert!(
        !html.contains("data-tsd-source"),
        "nothing tags a production-mode serve of the package's config:\n{html}\n{}",
        server.output()
    );
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}
