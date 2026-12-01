//! A plain `.svg` import under a plugin that may componentize it (a transform
//! hook: lovable-tagger's shape, so every Lovable project) is marked
//! `?import`, as Vite's import analysis marks every import that is neither
//! JS nor CSS (isExplicitImportRequired), and the page preloads that url.
//! The `?import` url is the module whoever asks (Vite's isTransformRequest),
//! and the bare url is the file to anything but a `Sec-Fetch-Dest: script`
//! request, with sirv's validators, so the module script and the `<img src>`
//! never share a cache key: a cache between the browser and the server that
//! keys on the url alone could hand the module script the image, which the
//! browser refuses for its MIME type, and the page went blank.

use crate::{App, Response, Server, INDEX_HTML};
use axum::body::Body;
use axum::http::Request;

/// A `pre` plugin with a transform hook that claims nothing: with one in the
/// config, any svg may be componentized, so a plain svg import compiles.
const TRANSFORM_PLUGIN: &str = r#"export default [{
  name: "tagger-like",
  enforce: "pre",
  transform() {
    return null;
  },
}];
"#;

/// The svg, past assetsInlineLimit so its url module exports the url.
fn hero_svg() -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">{}</svg>"#,
        r#"<rect width="10" height="10"/>"#.repeat(160)
    )
}

fn app() -> App {
    App::new(&[
        (
            "package.json",
            r#"{"name":"svg-import-mark","version":"1.0.0","type":"module"}"#,
        ),
        ("oj.plugins.mjs", TRANSFORM_PLUGIN),
        ("src/assets/hero.svg", &hero_svg()),
        (
            "src/main.js",
            "import a from \"./assets/hero.svg\";\nimport b from \"/src/assets/hero.svg\";\nwindow.__HERO = [a, b];\n",
        ),
        ("index.html", INDEX_HTML),
    ])
}

async fn get_with(server: &Server, path: &str, headers: &[(&str, &str)]) -> Response {
    let mut req = Request::get(path);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    server.request(req.body(Body::empty()).unwrap()).await
}

fn header<'a>(res: &'a Response, name: &str) -> &'a str {
    res.headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_componentizable_svg_import_is_marked_import_and_preloaded_so() {
    let app = app();
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    assert_eq!(
        main.matches("\"/src/assets/hero.svg?import\"").count(),
        2,
        "the relative and the root-absolute import, marked `?import`:\n{main}"
    );
    assert!(
        !main.contains("\"/src/assets/hero.svg\""),
        "no import names the bare url the `<img src>` fetches:\n{main}"
    );
    if crate::crawled(&app.root).await {
        let html = server.text("/").await;
        assert!(
            html.contains(r#"<link rel="modulepreload" href="/src/assets/hero.svg?import" />"#),
            "the page preloads the import's url, never the bare one:\n{html}"
        );
        assert!(!html.contains(r#"href="/src/assets/hero.svg""#), "{html}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_import_url_is_the_module_whoever_asks() {
    let server = app().serve().await;
    // Vite's isTransformRequest: an `?import` url is a module request
    // whatever its fetch destination, even one with none.
    for headers in [
        vec![],
        vec![("sec-fetch-dest", "script")],
        vec![("sec-fetch-dest", "image")],
        vec![("sec-fetch-dest", "empty")],
    ] {
        let res = get_with(&server, "/src/assets/hero.svg?import", &headers).await;
        assert_eq!(res.status, 200, "{headers:?}: {}", res.body);
        assert!(
            header(&res, "content-type").starts_with("text/javascript"),
            "{headers:?}: {}",
            header(&res, "content-type")
        );
        assert!(
            res.body.contains("export default \"/src/assets/hero.svg\""),
            "{headers:?}: the url module exports the bare url:\n{}",
            res.body
        );
    }
    // The HMR stamp rides along, as Vite's importAnalysis appends it.
    let stamped = get_with(&server, "/src/assets/hero.svg?import&t=1700000000000", &[]).await;
    assert_eq!(stamped.status, 200, "{}", stamped.body);
    assert!(
        stamped
            .body
            .contains("export default \"/src/assets/hero.svg\""),
        "{}",
        stamped.body
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bare_url_is_the_file_with_sirvs_validators_unless_a_script_asks() {
    let app = app();
    let server = app.serve().await;
    let size = std::fs::metadata(app.root.join("src/assets/hero.svg"))
        .unwrap()
        .len();
    // The `<img src>`, a fetch, and a request with no fetch metadata (a
    // proxy that drops it, a browser that sends none): the file, as Vite's
    // static middleware serves it, with sirv's headers.
    for headers in [
        vec![("sec-fetch-dest", "image")],
        vec![("sec-fetch-dest", "empty")],
        vec![],
    ] {
        let res = get_with(&server, "/src/assets/hero.svg", &headers).await;
        assert_eq!(res.status, 200, "{headers:?}: {}", res.body);
        assert_eq!(header(&res, "content-type"), "image/svg+xml", "{headers:?}");
        assert_eq!(header(&res, "cache-control"), "no-cache", "{headers:?}");
        assert!(
            header(&res, "etag").starts_with(&format!("W/\"{size}-")),
            "{headers:?}: sirv's `W/\"<size>-<mtime>\"`: {:?}",
            header(&res, "etag")
        );
        assert!(
            !header(&res, "last-modified").is_empty(),
            "{headers:?}: Last-Modified"
        );
        assert!(
            header(&res, "vary").contains("sec-fetch-dest"),
            "{headers:?}: a script request gets another body: {:?}",
            header(&res, "vary")
        );
        assert!(res.body.starts_with("<svg"), "{headers:?}: {}", res.body);
    }
    let first = get_with(
        &server,
        "/src/assets/hero.svg",
        &[("sec-fetch-dest", "image")],
    )
    .await;
    let etag = header(&first, "etag").to_string();
    let same = get_with(
        &server,
        "/src/assets/hero.svg",
        &[("sec-fetch-dest", "image"), ("if-none-match", &etag)],
    )
    .await;
    assert_eq!(same.status, 304, "an unchanged file is a 304");
    // Vite's transformMiddleware takes a `Sec-Fetch-Dest: script` request as
    // a module request whatever its url: an import oj did not rewrite.
    let script = get_with(
        &server,
        "/src/assets/hero.svg",
        &[("sec-fetch-dest", "script")],
    )
    .await;
    assert_eq!(script.status, 200, "{}", script.body);
    assert!(
        header(&script, "content-type").starts_with("text/javascript"),
        "{}",
        header(&script, "content-type")
    );
    assert!(
        script
            .body
            .contains("export default \"/src/assets/hero.svg\""),
        "{}",
        script.body
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_root_absolute_import_under_the_root_takes_the_mark_a_relative_one_takes() {
    // Vite's resolver finds `/src/hero.png` under the root and its import
    // analysis marks the import as it marks `./hero.png`; oj left the url
    // as written, the bare url its `<img src>` fetches. A stylesheet's takes
    // `?import` the same way.
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"root-absolute-marks","version":"1.0.0"}"#,
        ),
        ("src/a.css", ".a { color: red }\n"),
        (
            "src/main.js",
            "import \"/src/a.css\";\nimport hero from \"/src/hero.png\";\nimport fine from \"/src/fine.js\";\nwindow.__HERO = [hero, fine];\n",
        ),
        ("src/fine.js", "export default 1;\n"),
        ("index.html", INDEX_HTML),
    ]);
    std::fs::write(app.root.join("src/hero.png"), crate::assets::PNG_1X1).unwrap();
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    assert!(main.contains("\"/src/hero.png?url\""), "{main}");
    assert!(main.contains("\"/src/a.css?import\""), "{main}");
    assert!(
        main.contains("\"/src/fine.js\""),
        "a script takes no mark:\n{main}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_packages_svg_import_is_marked_too_and_is_the_module_without_fetch_metadata() {
    // Vite's import analysis marks the import wherever it resolved; oj left
    // a package's asset at its bare url, which a client that sends no
    // `Sec-Fetch-Dest` (Safari before 16.4, plain http at a LAN address, a
    // proxy that drops it) could only have answered by the header.
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"package-svg-import","version":"1.0.0","type":"module","dependencies":{"ui-kit":"1.0.0"}}"#,
        ),
        ("oj.plugins.mjs", TRANSFORM_PLUGIN),
        (
            "node_modules/ui-kit/package.json",
            r#"{"name":"ui-kit","version":"1.0.0","type":"module"}"#,
        ),
        ("node_modules/ui-kit/logo.svg", &hero_svg()),
        (
            "src/main.js",
            "import logo from \"ui-kit/logo.svg\";\nwindow.__LOGO = logo;\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    assert!(
        main.contains("\"/node_modules/ui-kit/logo.svg?import\""),
        "{main}"
    );
    let module = get_with(&server, "/node_modules/ui-kit/logo.svg?import", &[]).await;
    assert_eq!(module.status, 200, "{}", module.body);
    assert!(
        header(&module, "content-type").starts_with("text/javascript"),
        "{}",
        header(&module, "content-type")
    );
    assert!(
        module
            .body
            .contains("export default \"/node_modules/ui-kit/logo.svg\""),
        "{}",
        module.body
    );
    let file = get_with(
        &server,
        "/node_modules/ui-kit/logo.svg",
        &[("sec-fetch-dest", "image")],
    )
    .await;
    assert_eq!(file.status, 200, "{}", file.body);
    assert_eq!(header(&file, "content-type"), "image/svg+xml");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raw_asset_file_carries_sirvs_validators_and_answers_ranges() {
    // A png's import is marked `?url` already; its bare url is the `<img
    // src>`'s file, which Vite's static middleware serves with validators.
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"raw-asset-validators","version":"1.0.0"}"#,
        ),
        (
            "src/main.js",
            "import hero from \"./hero.png\";\nwindow.__HERO = hero;\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    std::fs::write(app.root.join("src/hero.png"), crate::assets::PNG_1X1).unwrap();
    let server = app.serve().await;
    let res = get_with(&server, "/src/hero.png", &[("sec-fetch-dest", "image")]).await;
    assert_eq!(res.status, 200);
    assert_eq!(header(&res, "content-type"), "image/png");
    assert_eq!(header(&res, "cache-control"), "no-cache");
    assert!(!header(&res, "last-modified").is_empty());
    let etag = header(&res, "etag").to_string();
    assert!(etag.starts_with("W/\""), "{etag:?}");
    let same = get_with(
        &server,
        "/src/hero.png",
        &[("sec-fetch-dest", "image"), ("if-none-match", &etag)],
    )
    .await;
    assert_eq!(same.status, 304);
    let range = get_with(&server, "/src/hero.png", &[("range", "bytes=0-3")]).await;
    assert_eq!(range.status, 206, "{}", range.body);
    assert_eq!(header(&range, "content-range"), "bytes 0-3/69");
}
