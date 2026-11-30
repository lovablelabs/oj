// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! An asset imported `?no-inline` keeps that query on the url its module
//! exports (Vite's fileToDevUrl builds the url from the id, query included;
//! only `?url` is removed, by removeUrlQuery), so the page's `<img src>`
//! fetches `/src/icons/a.png?no-inline`. Vite serves that request as the
//! file: its transformMiddleware takes a request through transformRequest
//! only when it is a module request (`?import`, `Sec-Fetch-Dest: script`, a
//! script or style extension; isTransformRequest), and its static middleware
//! answers everything else with the bytes under the clean url. The module
//! import itself always carries `?import`, as importAnalysis marks every
//! import that is not a script or a stylesheet (isExplicitImportRequired).

use axum::body::Body;
use axum::http::Request;

use crate::assets::PNG_1X1;
use crate::{App, INDEX_HTML};

fn app() -> App {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"no-inline-asset","version":"1.0.0"}"#,
        ),
        (
            "src/main.js",
            "import icon from \"./icons/a.png?no-inline\";\n\
             import abs from \"/src/icons/a.png?no-inline\";\n\
             import spelled from \"./icons/a.png?no-inline=1\";\n\
             import kept from \"./icons/a.png?url&no-inline\";\n\
             const icons = import.meta.glob(\"./icons/*.png\", \
             { eager: true, import: \"default\", query: \"?no-inline\" });\n\
             window.__ICON = icon;\nwindow.__KEPT = kept;\nwindow.__ICONS = icons;\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    std::fs::create_dir_all(app.root.join("src/icons")).unwrap();
    std::fs::write(app.root.join("src/icons/a.png"), PNG_1X1).unwrap();
    app
}

#[tokio::test(flavor = "multi_thread")]
async fn no_inline_import_is_marked_a_module_request() {
    let app = app();
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    // The relative import, the root-absolute one and the glob's all carry
    // Vite's `?import` mark, so the server tells them from the `<img src>`
    // fetch of the exported url even where the browser sends no fetch
    // metadata (plain http on a LAN address, a proxy that drops it); so does
    // another spelling of the query (Vite's `[?&]no-inline\b`).
    assert_eq!(
        main.matches("\"/src/icons/a.png?no-inline&import\"")
            .count(),
        3,
        "the `?no-inline` imports are marked `&import`:\n{main}"
    );
    assert!(
        main.contains("\"/src/icons/a.png?no-inline=1&import\""),
        "`?no-inline=1` is marked too:\n{main}"
    );
    assert!(
        main.contains("\"/src/icons/a.png?url&no-inline\""),
        "`?url&no-inline` is left as written, `url` being a mark already:\n{main}"
    );
    // The page preloads the module under the url the import names, never
    // the url the `<img src>` fetches.
    if crate::crawled(&app.root).await {
        let html = server.text("/").await;
        assert!(
            html.contains(r#"href="/src/icons/a.png?no-inline&amp;import""#),
            "{html}"
        );
        assert!(
            !html.contains(r#"href="/src/icons/a.png?no-inline""#),
            "{html}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_inline_module_exports_the_url_with_its_query() {
    let app = app();
    let server = app.serve().await;
    // The module import (oj's mark, Vite's, and the browser's own word for
    // one) exports the url with `?no-inline` kept, `?url` and `?import`
    // removed.
    let module_requests = [
        ("/src/icons/a.png?no-inline&import", None),
        ("/src/icons/a.png?url&no-inline", None),
        ("/src/icons/a.png?no-inline", Some("script")),
    ];
    for (url, dest) in module_requests {
        let mut req = Request::get(url);
        if let Some(dest) = dest {
            req = req.header("sec-fetch-dest", dest);
        }
        let res = server.request(req.body(Body::empty()).unwrap()).await;
        assert_eq!(res.status, 200, "{url} {dest:?}");
        assert_eq!(
            res.headers["content-type"], "text/javascript",
            "{url} {dest:?}"
        );
        assert_eq!(
            res.body.trim(),
            "export default \"/src/icons/a.png?no-inline\";",
            "{url} {dest:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_inline_url_fetched_as_a_resource_is_the_file() {
    let app = app();
    let server = app.serve().await;
    // The exported url from an `<img src>`, from `fetch()`, and from a
    // client that sends no fetch metadata: the image's bytes, never the
    // module. The one url has two bodies, so the response varies on the
    // header that picks between them.
    for dest in [Some("image"), Some("empty"), None] {
        let mut req = Request::get("/src/icons/a.png?no-inline");
        if let Some(dest) = dest {
            req = req.header("sec-fetch-dest", dest);
        }
        let res = server.request(req.body(Body::empty()).unwrap()).await;
        assert_eq!(res.status, 200, "{dest:?}");
        assert_eq!(res.headers["content-type"], "image/png", "{dest:?}");
        assert!(
            !res.body.contains("export default") && res.body.contains("PNG"),
            "{dest:?}: the bytes, got:\n{}",
            res.body
        );
        assert!(
            res.headers
                .get_all("vary")
                .iter()
                .any(|v| v.to_str().unwrap().contains("sec-fetch-dest")),
            "{dest:?}: varies on sec-fetch-dest: {:?}",
            res.headers
        );
    }
    // Another spelling exports itself; its `<img>` fetch is the file too.
    let spelled = server.text("/src/icons/a.png?no-inline=1&import").await;
    assert_eq!(
        spelled.trim(),
        "export default \"/src/icons/a.png?no-inline=1\";"
    );
    let req = Request::get("/src/icons/a.png?no-inline=1")
        .header("sec-fetch-dest", "image")
        .body(Body::empty())
        .unwrap();
    let res = server.request(req).await;
    assert_eq!(res.headers["content-type"], "image/png");
    // The file comes with sirv's validators and byte ranges, as from Vite's
    // static middleware: a `<video src>` in Safari plays only off a 206.
    let req = Request::get("/src/icons/a.png?no-inline")
        .header("sec-fetch-dest", "video")
        .header("range", "bytes=0-3")
        .body(Body::empty())
        .unwrap();
    let res = server.request(req).await;
    assert_eq!(res.status, 206, "{:?}", res.headers);
    assert_eq!(res.headers["content-range"], "bytes 0-3/69");
    assert!(res.headers.contains_key("etag"), "{:?}", res.headers);
    // A module import of the same url varies on it too.
    let req = Request::get("/src/icons/a.png?no-inline")
        .header("sec-fetch-dest", "script")
        .body(Body::empty())
        .unwrap();
    let res = server.request(req).await;
    assert_eq!(res.headers["content-type"], "text/javascript");
    assert!(
        res.headers
            .get_all("vary")
            .iter()
            .any(|v| v.to_str().unwrap().contains("sec-fetch-dest")),
        "{:?}",
        res.headers
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn public_asset_under_no_inline_is_marked_and_told_from_its_fetch() {
    // A public file imported by its url with `?no-inline`: the same mark
    // (importAnalysis marks it like any asset import; servePublicMiddleware
    // steps aside for the mark, isImportRequest), the same two answers.
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"no-inline-public","version":"1.0.0"}"#,
        ),
        (
            "src/main.js",
            "import logo from \"/assets/logo.png?no-inline\";\nwindow.__LOGO = logo;\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    std::fs::create_dir_all(app.root.join("public/assets")).unwrap();
    std::fs::write(app.root.join("public/assets/logo.png"), PNG_1X1).unwrap();
    let server = app.serve().await;

    let main = server.text("/src/main.js").await;
    assert!(
        main.contains("\"/assets/logo.png?no-inline&import\""),
        "the public asset's `?no-inline` import is marked:\n{main}"
    );
    let module = server.text("/assets/logo.png?no-inline&import").await;
    assert_eq!(
        module.trim(),
        "export default \"/assets/logo.png?no-inline\";"
    );
    // By its public url, and by its path under the public dir, which is no
    // public url (checkPublicFile) but the file all the same.
    for (url, dest) in [
        ("/assets/logo.png?no-inline", Some("image")),
        ("/assets/logo.png?no-inline", None),
        ("/public/assets/logo.png?no-inline", Some("image")),
    ] {
        let mut req = Request::get(url);
        if let Some(dest) = dest {
            req = req.header("sec-fetch-dest", dest);
        }
        let res = server.request(req.body(Body::empty()).unwrap()).await;
        assert_eq!(res.status, 200, "{url} {dest:?}");
        assert_eq!(res.headers["content-type"], "image/png", "{url} {dest:?}");
        assert!(
            res.headers
                .get_all("vary")
                .iter()
                .any(|v| v.to_str().unwrap().contains("sec-fetch-dest")),
            "{url} {dest:?}: {:?}",
            res.headers
        );
    }
}
