// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj dev --source-tags` on a TanStack Start app: the server-rendered page
//! carries `data-tsd-source` on its elements (the SSR pipeline tags) and so
//! does the dev client bundle (the bundler's transform tags), each naming the
//! `<` of the element in its source file; without the flag, neither does,
//! page or bundle.

#[allow(dead_code)]
mod start_app;

use std::time::{Duration, Instant};

use start_app::{app, Server};

/// The first tag of `file` in `text`: its line and column.
fn first_tag(text: &str, file: &str) -> Option<(usize, usize)> {
    let needle = format!("data-tsd-source=\"{file}:");
    let at = text.find(&needle)? + needle.len();
    let rest = &text[at..];
    let end = rest.find('"')?;
    let (line, column) = rest[..end].split_once(':')?;
    Some((line.parse().ok()?, column.parse().ok()?))
}

/// What stands at a 1-based line and UTF-16 column of `path`.
fn text_at(path: &std::path::Path, line: usize, column: usize) -> String {
    let source = std::fs::read_to_string(path).unwrap();
    let units: Vec<u16> = source
        .lines()
        .nth(line - 1)
        .unwrap_or_default()
        .encode_utf16()
        .skip(column - 1)
        .take(16)
        .collect();
    String::from_utf16_lossy(&units)
}

fn client_chunks(root: &std::path::Path) -> String {
    let mut out = String::new();
    let mut stack = vec![root.join(".oj-cache")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "js")
                && path.to_string_lossy().contains("client-chunks")
            {
                out.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    out
}

#[test]
fn the_page_and_the_client_bundle_tag_their_elements_with_the_flag_only() {
    let Some(app) = app("source-tags") else {
        return;
    };
    let root = app.0.clone();

    let server = Server::oj_dev_with_args(&root, &["--source-tags"], &[]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}");
    let (line, column) = first_tag(&html, "/src/routes/index.tsx")
        .unwrap_or_else(|| panic!("the page's elements are tagged:\n{html}"));
    let at = text_at(&root.join("src/routes/index.tsx"), line, column);
    assert!(
        at.starts_with('<'),
        "the tag names the element's `<` ({line}:{column}): {at:?}"
    );
    assert!(
        html.contains("data-tsd-source=\"/src/routes/__root.tsx:"),
        "the root route's elements too:\n{html}"
    );
    // The client bundle tags the same elements the same, every one the page
    // carries, so hydration finds the attributes it rendered.
    let chunks = client_chunks(&root);
    assert!(
        chunks.contains(&format!(
            "\"data-tsd-source\": \"/src/routes/index.tsx:{line}:{column}\""
        )),
        "the client bundle tags the same elements"
    );
    let page_tags: Vec<&str> = html
        .match_indices("data-tsd-source=\"/src/")
        .map(|(at, _)| {
            let value = &html[at + "data-tsd-source=\"".len()..];
            &value[..value.find('"').unwrap()]
        })
        .collect();
    assert!(page_tags.len() >= 2, "{page_tags:?}");
    for tag in &page_tags {
        assert!(
            chunks.contains(&format!("\"data-tsd-source\": \"{tag}\"")),
            "{tag} is in the client bundle too"
        );
    }
    drop(server);

    // Without React Refresh (an editor's HMR gate reloads the page whole),
    // the client bundle is built by rolldown's own transform: tagged too.
    let server = Server::oj_dev_with_args(&root, &["--source-tags"], &[("OJ_HMR_GATE", "1")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}");
    assert_eq!(
        first_tag(&html, "/src/routes/index.tsx"),
        Some((line, column)),
        "the page is tagged as before:\n{html}"
    );
    assert!(
        client_chunks(&root).contains(&format!(
            "\"data-tsd-source\": \"/src/routes/index.tsx:{line}:{column}\""
        )),
        "the client bundle without refresh tags the same elements"
    );
    drop(server);

    // Without the flag: on a fresh cache, so the chunks on disk are this
    // run's and not the tagged runs'.
    std::fs::remove_dir_all(root.join(".oj-cache")).unwrap();
    let server = Server::oj_dev(&root);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}");
    assert!(
        !html.contains("data-tsd-source"),
        "nothing tags the page without the flag:\n{html}"
    );
    let chunks = client_chunks(&root);
    assert!(
        !chunks.is_empty() && !chunks.contains("data-tsd-source"),
        "nor the client bundle ({} bytes of chunks)",
        chunks.len()
    );
}

/// A route that uses react-three-fiber (R3F reads a dashed prop as a nested
/// path, so a tag on its elements throws in the renderer) is left alone under
/// the flag, on the page and in the client bundle, by the AST pass and by the
/// text form alike; the other routes' elements are tagged as ever.
#[test]
fn a_react_three_route_is_left_alone_on_the_page_and_in_the_client_bundle() {
    let Some(app) = app("source-tags-r3f") else {
        return;
    };
    let root = app.0.clone();
    // The about route as a scene: `three` is not installed, so the file is
    // one by its elements, which react-dom renders as custom elements.
    std::fs::write(
        root.join("src/routes/about.tsx"),
        r#"import { createRoute } from "@tanstack/react-router";

import { rootRoute } from "./__root";

export const aboutRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/about",
  component: Scene,
});

function Scene() {
  return (
    <mesh>
      <boxGeometry />
      <meshStandardMaterial color="hotpink" />
    </mesh>
  );
}
"#,
    )
    .unwrap();

    // With React Refresh, and without it (rolldown's own transform).
    for env in [&[][..], &[("OJ_HMR_GATE", "1")][..]] {
        let server = Server::oj_dev_with_args(&root, &["--source-tags"], env);
        let (status, html) = server.request("GET", "/about", &[]);
        assert_eq!(status, 200, "{html}");
        assert!(html.contains("<mesh"), "the scene renders:\n{html}");
        assert!(
            !html.contains("data-tsd-source=\"/src/routes/about.tsx:"),
            "the scene's elements carry no tag ({env:?}):\n{html}"
        );
        assert!(
            html.contains("data-tsd-source=\"/src/routes/__root.tsx:"),
            "the root route's elements still do ({env:?}):\n{html}"
        );
        let chunks = client_chunks(&root);
        assert!(
            chunks.contains("\"mesh\""),
            "the scene is in the client bundle"
        );
        assert!(
            !chunks.contains("/src/routes/about.tsx:"),
            "the client bundle leaves the scene alone too ({env:?})"
        );
        assert!(
            chunks.contains("/src/routes/__root.tsx:"),
            "and tags the root route ({env:?})"
        );
        drop(server);
    }
}

/// A private copy of the StyleX Start fixture (e2e/fixtures/start-stylex-app)
/// sharing its installed `node_modules`; None (after saying why) when the
/// fixture is not installed.
fn stylex_app(name: &str) -> Option<std::path::PathBuf> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-stylex-app")
        .canonicalize()
        .unwrap();
    if !fixture.join("node_modules/@stylexjs/unplugin").is_dir() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-stylex-app fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-stylex-app");
        return None;
    }
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "oj-start-stylex-tags-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().flatten() {
            if matches!(
                entry.file_name().to_str(),
                Some("node_modules" | "dist" | ".oj-cache")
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

/// The client bundle runs StyleX's reprint among its transforms; the tags go
/// in ahead of it, as the page's do, or the two name different columns and
/// hydration finds attributes the server never rendered.
#[test]
fn the_client_bundle_tags_a_stylex_module_where_the_page_does() {
    let Some(root) = stylex_app("source-tags") else {
        return;
    };
    let server = Server::oj_dev_with_args(&root, &["--source-tags"], &[]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}");
    let (line, column) = first_tag(&html, "/src/Card.tsx")
        .unwrap_or_else(|| panic!("the StyleX module's elements are tagged:\n{html}"));
    let at = text_at(&root.join("src/Card.tsx"), line, column);
    assert!(
        at.starts_with('<'),
        "the page names the source's `<` ({line}:{column}): {at:?}"
    );
    let page_tags: Vec<&str> = html
        .match_indices("data-tsd-source=\"/src/Card.tsx:")
        .map(|(at, _)| {
            let value = &html[at + "data-tsd-source=\"".len()..];
            &value[..value.find('"').unwrap()]
        })
        .collect();
    assert!(page_tags.len() >= 3, "{page_tags:?}");
    let chunks = client_chunks(&root);
    for tag in &page_tags {
        assert!(
            chunks.contains(&format!("\"data-tsd-source\": \"{tag}\"")),
            "{tag} is in the client bundle too"
        );
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// The client bundle the dev server serves now: the entry and every chunk it
/// names, and the modules behind its `import()`s (a hot bundle asks the dev
/// server for those by proxy id). Served, not read off the cache dir, where
/// the chunks of earlier generations linger.
fn served_client_bundle(dev: &Server) -> String {
    let (status, entry) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    let mut text = entry.clone();
    let mut seen = std::collections::HashSet::new();
    let mut queue = vec![entry];
    while let Some(code) = queue.pop() {
        for chunk in code
            .split(['"', '\''])
            .filter_map(|s| s.strip_prefix("./").or_else(|| s.strip_prefix("../")))
            .filter(|s| s.ends_with(".js"))
        {
            if seen.insert(chunk.to_string()) {
                let (_, code) = dev.request("GET", &format!("/@oj-start/{chunk}"), &[]);
                text.push_str(&code);
                queue.push(code);
            }
        }
        for proxy in lazy_proxies(&code) {
            if seen.insert(proxy.clone()) {
                let path = format!(
                    "/@oj-start/hmr/lazy?id={}&clientId=test",
                    percent_encode(&proxy)
                );
                let (status, code) = dev.request("GET", &path, &[]);
                assert_eq!(status, 200, "the module behind {proxy}\n{}", dev.output());
                text.push_str(&code);
                queue.push(code);
            }
        }
    }
    text
}

/// The proxy ids of the `import()`s in `code`, as a hot bundle renders them:
/// `requestLazy("<module>", "<proxy id>")`.
fn lazy_proxies(code: &str) -> Vec<String> {
    code.split("requestLazy(")
        .skip(1)
        .filter_map(|call| {
            let args = call.split_once(')')?.0;
            let (_, proxy) = args.split_once(", ")?;
            let end = proxy.rfind('"')?;
            serde_json::from_str::<String>(&proxy[..=end]).ok()
        })
        .collect()
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The bundle store keys a generation by the tags: on the cache a tagged
/// serve left, a serve without the flag must not restore the tagged bundle
/// (its page is untagged, so hydration would meet attributes it never
/// rendered), nor a tagged serve the untagged one. The existing test wipes
/// the cache between the two; this one keeps it, which is what a developer
/// toggling the flag does.
#[test]
fn a_bundle_built_tagged_is_never_restored_without_the_flag_nor_the_reverse() {
    let Some(app) = app("source-tags-store") else {
        return;
    };
    let root = app.0.clone();
    let boot = |args: &[&str]| -> (String, String, String) {
        let server = Server::oj_dev_with_args(&root, args, &[]);
        let (status, html) = server.request("GET", "/", &[]);
        assert_eq!(status, 200, "{html}");
        let bundle = served_client_bundle(&server);
        assert!(!bundle.is_empty());
        (html, bundle, server.output())
    };
    let tagged = "\"data-tsd-source\": \"/src/routes/index.tsx:";

    let (html, bundle, log) = boot(&["--source-tags"]);
    assert!(
        html.contains("data-tsd-source=\"/src/routes/index.tsx:") && bundle.contains(tagged),
        "the first serve tags page and bundle\n{log}"
    );

    let (html, bundle, log) = boot(&[]);
    assert!(!html.contains("data-tsd-source"), "{html}");
    assert!(
        !bundle.contains("data-tsd-source"),
        "the tagged bundle was restored for a serve without the flag\n{log}"
    );

    let (html, bundle, log) = boot(&["--source-tags"]);
    assert!(
        html.contains("data-tsd-source=\"/src/routes/index.tsx:") && bundle.contains(tagged),
        "the untagged bundle was restored for a tagged serve\n{log}"
    );
}

/// An edit to a route file under an editor's HMR gate (the page reloads
/// whole, the bundle is rebuilt): the page's tags and the client bundle's
/// name the positions of the file as it is now, and agree.
#[test]
fn an_edit_to_a_route_moves_its_tags_on_the_page_and_in_the_client_bundle() {
    let Some(app) = app("source-tags-edit") else {
        return;
    };
    let root = app.0.clone();
    let server = Server::oj_dev_with_args(&root, &["--source-tags"], &[("OJ_HMR_GATE", "1")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}");
    let (line, column) = first_tag(&html, "/src/routes/index.tsx")
        .unwrap_or_else(|| panic!("the page's elements are tagged:\n{html}"));
    let was = format!("/src/routes/index.tsx:{line}:{column}\"");
    assert!(
        served_client_bundle(&server).contains(&format!("\"data-tsd-source\": \"{was}")),
        "the bundle tags the element the page does"
    );

    // Two lines above everything: every element moves down two, columns kept.
    let path = root.join("src/routes/index.tsx");
    let source = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("// an editor's edit\n// and another line\n{source}"),
    )
    .unwrap();
    let now = format!("/src/routes/index.tsx:{}:{column}\"", line + 2);
    let deadline = Instant::now() + start_app::WAIT;
    loop {
        let (status, html) = server.request("GET", "/", &[]);
        let bundle = served_client_bundle(&server);
        if status == 200
            && first_tag(&html, "/src/routes/index.tsx") == Some((line + 2, column))
            && bundle.contains(&format!("\"data-tsd-source\": \"{now}"))
        {
            assert!(
                !html.contains(&was) && !bundle.contains(&was),
                "no stale tag on either side\n{}",
                server.output()
            );
            let at = text_at(&path, line + 2, column);
            assert!(
                at.starts_with('<'),
                "the tag names the `<` of the edited file: {at:?}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the tags did not follow the edit (page {status}, first tag {:?}, bundle has new tag: {})\n{}",
            first_tag(&html, "/src/routes/index.tsx"),
            bundle.contains(&now),
            server.output()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}
