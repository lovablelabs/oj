// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A module's ETag is of its transformed output, as under Vite (the
//! transform result's `etag` is a hash of the code it serves), not of the
//! compile's inputs. The output can change with the file unchanged: an
//! import that resolves elsewhere once a dependency's `exports` moved a
//! target (a workspace package's package.json, whose change restarts the
//! dev server), or a glob whose matches changed. The ETag used to be the
//! compile key, which is of the source, the url and the compile settings:
//! after the restart the importer compiled to new code under the same key,
//! the browser's `If-None-Match` was answered 304, and the page ran its old
//! copy, which imported a path the server no longer had (404).

use axum::body::Body;
use axum::http::Request;

use crate::{App, INDEX_HTML};

/// The dependency's package.json, exporting `./x` from `file`.
fn exports(file: &str) -> String {
    format!(r#"{{"name":"dep","version":"1.0.0","type":"module","exports":{{"./x":"./{file}"}}}}"#)
}

/// An app importing `dep/x` from a workspace package linked into
/// node_modules, as a monorepo's are.
fn app() -> App {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"etag-app","version":"1.0.0","dependencies":{"dep":"1.0.0"}}"#,
        ),
        ("packages/dep/package.json", &exports("a.js")),
        ("packages/dep/a.js", "export const X = \"from a\";\n"),
        ("packages/dep/b.js", "export const X = \"from b\";\n"),
        (
            "src/main.js",
            "import { X } from \"dep/x\";\nwindow.__X = X;\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    let link = app.root.join("node_modules/dep");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("../packages/dep", link).unwrap();
    app
}

fn with_etag(path: &str, etag: &str) -> Request<Body> {
    Request::get(path)
        .header("if-none-match", etag)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_whose_import_resolves_elsewhere_gets_a_new_etag_with_its_file_unchanged() {
    let app = app();
    let (first_etag, first_body) = {
        let server = app.serve().await;
        let first = server.get("/src/main.js").await;
        assert_eq!(first.status, 200, "{}", first.body);
        let etag = first.headers["etag"].to_str().unwrap().to_string();
        assert!(
            first.body.contains("a.js"),
            "the import does not resolve to the package's export:\n{}",
            first.body
        );
        // The same output again: the browser's copy is current.
        let again = server.request(with_etag("/src/main.js", &etag)).await;
        assert_eq!(again.status, 304, "{}", again.body);
        (etag, first.body)
    };

    // The package moves the export; its package.json change restarts the
    // dev server, which compiles the unchanged importer anew.
    app.write(&[("packages/dep/package.json", &exports("b.js"))]);
    let server = app.serve().await;
    let moved = server.request(with_etag("/src/main.js", &first_etag)).await;
    assert_eq!(
        moved.status, 200,
        "the importer's output changed, and its old ETag was taken for current:\n{}",
        moved.body
    );
    assert!(
        moved.body.contains("b.js") && !moved.body.contains("a.js"),
        "the importer does not import the moved export:\n{}",
        moved.body
    );
    assert_ne!(first_body, moved.body);
    let moved_etag = moved.headers["etag"].to_str().unwrap().to_string();
    assert_ne!(moved_etag, first_etag, "the ETag follows the output");
    // Its new copy is current, and stays so across a server that compiles
    // the same output.
    let current = server.request(with_etag("/src/main.js", &moved_etag)).await;
    assert_eq!(current.status, 304, "{}", current.body);
    drop(server);
    let server = app.serve().await;
    let same = server.request(with_etag("/src/main.js", &moved_etag)).await;
    assert_eq!(same.status, 304, "{}", same.body);
}

fn etag_of(res: &crate::Response) -> String {
    res.headers["etag"].to_str().unwrap().to_string()
}

/// Polls `path` with `etag` until the watcher's work shows: a 200 whose
/// body `is_new` accepts. A 304 is the old output still standing; a 200 of
/// another body, or a 500, is a compile that raced the write and read it
/// half done.
async fn served_anew(
    server: &crate::Server,
    path: &str,
    etag: &str,
    is_new: impl Fn(&str) -> bool,
) -> crate::Response {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let res = server.request(with_etag(path, etag)).await;
        if res.status == 200 && is_new(&res.body) {
            return res;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the new output never came; the last answer was {}:\n{}",
            res.status,
            res.body
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Vite's importMetaGlob plugin invalidates a glob's importer when a file
/// joins or leaves its pattern (`hotUpdate`), and the importer's next
/// transform carries a new `etag`. oj re-expands the importer the same way;
/// its source is unchanged, so only a tag of the output moves.
#[tokio::test(flavor = "multi_thread")]
async fn a_glob_whose_matches_changed_gets_a_new_etag_with_its_file_unchanged() {
    let app = App::new(&[
        ("package.json", r#"{"name":"etag-glob","version":"1.0.0"}"#),
        ("src/pages/a.js", "export default \"a\";\n"),
        (
            "src/main.js",
            "export const pages = import.meta.glob(\"./pages/*.js\");\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    let first = server.get("/src/main.js").await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert!(first.body.contains("/src/pages/a.js"), "{}", first.body);
    assert!(!first.body.contains("/src/pages/b.js"), "{}", first.body);
    let etag = etag_of(&first);
    // Weak, as Vite's `getEtag(code, { weak: true })`: the plain and gzip
    // bodies of one representation share it.
    assert!(
        etag.starts_with("W/\"") && etag.ends_with('"'),
        "a weak validator: {etag}"
    );
    let again = server.request(with_etag("/src/main.js", &etag)).await;
    assert_eq!(again.status, 304, "{}", again.body);
    assert_eq!(again.body, "", "a 304 carries no body");
    assert_eq!(etag_of(&again), etag, "the 304 names the tag it confirms");
    assert_eq!(again.headers["cache-control"], "no-cache");

    // A page joins the glob. The importer's file is as it was.
    app.write(&[("src/pages/b.js", "export default \"b\";\n")]);
    let joined = served_anew(&server, "/src/main.js", &etag, |body| {
        body.contains("/src/pages/b.js")
    })
    .await;
    assert!(
        joined.body.contains("/src/pages/a.js"),
        "the importer lost the first page:\n{}",
        joined.body
    );
    let joined_etag = etag_of(&joined);
    assert_ne!(joined_etag, etag, "the ETag follows the output");
    let current = server
        .request(with_etag("/src/main.js", &joined_etag))
        .await;
    assert_eq!(current.status, 304, "{}", current.body);

    // A page leaves it: the output is the first one again, and so is its
    // tag (Vite's is of the code alone, so a browser holding the first
    // copy has the current one).
    std::fs::remove_file(app.root.join("src/pages/b.js")).unwrap();
    let left = served_anew(&server, "/src/main.js", &joined_etag, |body| {
        body == first.body
    })
    .await;
    assert_eq!(etag_of(&left), etag);
}

/// An edit to the file itself: the tag of the output moves with the output,
/// as the compile key's did with the source.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_within_one_server_gets_a_new_etag() {
    let app = App::new(&[
        ("package.json", r#"{"name":"etag-edit","version":"1.0.0"}"#),
        ("src/main.js", "export const n = 1;\n"),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    let first = server.get("/src/main.js").await;
    assert_eq!(first.status, 200, "{}", first.body);
    let etag = etag_of(&first);
    let again = server.request(with_etag("/src/main.js", &etag)).await;
    assert_eq!(again.status, 304, "{}", again.body);

    app.write(&[("src/main.js", "export const n = 1234;\n")]);
    let edited = served_anew(&server, "/src/main.js", &etag, |body| body.contains("1234")).await;
    let edited_etag = etag_of(&edited);
    assert_ne!(edited_etag, etag);
    let current = server
        .request(with_etag("/src/main.js", &edited_etag))
        .await;
    assert_eq!(current.status, 304, "{}", current.body);

    // Back to the first source: the first output, and the first tag.
    app.write(&[("src/main.js", "export const n = 1;\n")]);
    let back = served_anew(&server, "/src/main.js", &edited_etag, |body| {
        body == first.body
    })
    .await;
    assert_eq!(etag_of(&back), etag);
}

/// The code before its `sourceMappingURL` line.
fn code_of(body: &str) -> &str {
    body.split("\n//# sourceMappingURL=").next().unwrap()
}

/// An edit the compile drops, a type annotation, moves the map and nothing
/// else the browser sees. The tag is of the whole body, map included, so
/// the browser gets the new map. Vite's tag is of the code and its `send`
/// appends the map after the comparison, so it answers 304 here.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_that_moves_only_the_map_gets_a_new_etag() {
    let app = App::new(&[
        ("package.json", r#"{"name":"etag-map","version":"1.0.0"}"#),
        ("src/main.ts", "export const n = 1;\n"),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    let first = server.get("/src/main.ts").await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert!(first.body.contains("sourceMappingURL="), "{}", first.body);
    let etag = etag_of(&first);

    app.write(&[("src/main.ts", "export const n: number = 1;\n")]);
    let typed = served_anew(&server, "/src/main.ts", &etag, |body| body != first.body).await;
    assert_eq!(
        code_of(&typed.body),
        code_of(&first.body),
        "the compile dropped the annotation: the code is as it was"
    );
    assert_ne!(etag_of(&typed), etag, "the tag follows the map");
    let current = server
        .request(with_etag("/src/main.ts", &etag_of(&typed)))
        .await;
    assert_eq!(current.status, 304, "{}", current.body);
}

/// A url with a query is validated like a bare one: Vite's `send` compares
/// `If-None-Match` for every transform request, `?import` ones included.
/// oj answered every queried url in full.
#[tokio::test(flavor = "multi_thread")]
async fn a_url_with_a_query_is_validated_too() {
    let app = App::new(&[
        ("package.json", r#"{"name":"etag-query","version":"1.0.0"}"#),
        ("src/main.js", "export const n = 1;\n"),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    let first = server.get("/src/main.js?import").await;
    assert_eq!(first.status, 200, "{}", first.body);
    let etag = etag_of(&first);
    let again = server
        .request(with_etag("/src/main.js?import", &etag))
        .await;
    assert_eq!(again.status, 304, "{}", again.body);
    assert_eq!(again.body, "");
    assert_eq!(etag_of(&again), etag);
    let other = server
        .request(with_etag("/src/main.js?import", "W/\"0000000000000000\""))
        .await;
    assert_eq!(other.status, 200, "{}", other.body);
}
