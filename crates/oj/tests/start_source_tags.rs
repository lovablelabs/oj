// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj dev --source-tags` on a TanStack Start app: the server-rendered page
//! carries `data-tsd-source` on its elements (the SSR pipeline tags) and so
//! does the dev client bundle (the bundler's transform tags), each naming the
//! `<` of the element in its source file; without the flag, neither does,
//! page or bundle.

#[allow(dead_code)]
mod start_app;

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
