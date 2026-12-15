// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The Start bundle plugins through a real rolldown bundle over temp files
//! (no plugin host): what each import convention becomes in the output.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rolldown::{BundlerBuilder, BundlerOptions, InputItem, OutputFormat, Platform};
use rolldown_plugin::__inner::{Pluginable, SharedPluginable};

use super::alias::AppAliasPlugin;
use super::assets::{AssetMode, DevStyleState, Emitter, LinkedSheets, StartAssetsPlugin, Styles};
use super::code::{CodeTarget, StartCodePlugin};
use super::errors::{unresolved_import_in, BundleError};
use super::facts::normalize_alias;
use super::shims::NodeBuiltinShims;
use super::StartConfig;

struct App {
    dir: PathBuf,
}

impl App {
    fn new(files: &[(&str, &str)]) -> App {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "oj-start-bundle-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        for (name, body) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        App { dir }
    }

    fn start(&self) -> StartConfig {
        super::dev::tests::start_at(&self.dir)
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // An in-process plugin host moves the whole test process into its
        // app root: step out before the root goes, or every later
        // `current_dir()` (rolldown's diagnostics) fails.
        if std::env::current_dir().map_or(true, |cwd| cwd.starts_with(&self.dir)) {
            let _ = std::env::set_current_dir(std::env::temp_dir());
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The bundle of `entry` with `plugins`; the output's code, or its error.
async fn bundle(
    app: &App,
    entry: &str,
    plugins: Vec<SharedPluginable>,
) -> Result<String, BundleError> {
    Ok(bundle_output(app, entry, plugins)
        .await?
        .iter()
        .filter_map(|o| match o {
            rolldown_common::Output::Chunk(c) => Some(c.code.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// The bundle of `entry` with `plugins`; its outputs, or its error.
async fn bundle_output(
    app: &App,
    entry: &str,
    plugins: Vec<SharedPluginable>,
) -> Result<Vec<rolldown_common::Output>, BundleError> {
    bundle_split(app, entry, plugins, None).await
}

/// `bundle_output`, split into chunks as `code_splitting` says.
async fn bundle_split(
    app: &App,
    entry: &str,
    plugins: Vec<SharedPluginable>,
    code_splitting: Option<rolldown_common::CodeSplittingMode>,
) -> Result<Vec<rolldown_common::Output>, BundleError> {
    bundle_with(app, entry, plugins, |options| {
        options.code_splitting = code_splitting
    })
    .await
}

/// `bundle_output` with the options `set` adjusts.
async fn bundle_with(
    app: &App,
    entry: &str,
    plugins: Vec<SharedPluginable>,
    set: impl FnOnce(&mut BundlerOptions),
) -> Result<Vec<rolldown_common::Output>, BundleError> {
    let mut options = BundlerOptions {
        input: Some(vec![InputItem {
            name: Some("entry".into()),
            import: app.dir.join(entry).to_string_lossy().into_owned(),
        }]),
        cwd: Some(app.dir.clone()),
        platform: Some(Platform::Browser),
        format: Some(OutputFormat::Esm),
        ..Default::default()
    };
    set(&mut options);
    let mut bundler = BundlerBuilder::default()
        .with_plugins(plugins)
        .with_options(options)
        .build()
        .map_err(|errs| BundleError::from_diagnostics(&errs.into_vec()))?;
    let out = bundler
        .generate()
        .await
        .map_err(|errs| BundleError::from_diagnostics(&errs.into_vec()))?;
    let _ = bundler.close().await;
    if let Some(err) = unresolved_import_in(&out.warnings) {
        return Err(err);
    }
    Ok(out.assets)
}

fn dev_assets(app: &App, css_urls: &Arc<Mutex<LinkedSheets>>) -> SharedPluginable {
    Pluginable::new_shared(StartAssetsPlugin::new(
        &app.dir,
        Arc::new(Styles::new(&app.start())),
        AssetMode::Dev {
            css_urls: Arc::clone(css_urls),
            state: Arc::new(DevStyleState::default()),
            url_base: String::new(),
        },
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_asset_imports_point_at_the_dev_server() {
    let app = App::new(&[
        (
            "src/entry.js",
            r#"import raw from "./note.txt?raw";
import url from "./logo.png";
import inline from "./dot.png?inline";
import icon from "./icon.svg";
import kept from "./icon.svg?no-inline";
import sprite from "./sprite.svg";
import worker from "./w.js?worker&url";
import "./plain.css";
import styles from "./card.module.css";
console.log(raw, url, inline, icon, kept, sprite, worker, styles.card);
"#,
        ),
        // Over Vite's default `build.assetsInlineLimit` (4096 bytes).
        (
            "src/sprite.svg",
            &format!("<svg>{}</svg>", "<g/>".repeat(2000)),
        ),
        ("src/note.txt", "hello raw"),
        ("src/logo.png", "png-bytes"),
        ("src/dot.png", "dot"),
        ("src/icon.svg", "<svg/>"),
        ("src/w.js", "self.onmessage = () => {};"),
        ("src/plain.css", ".plain { color: red }"),
        ("src/card.module.css", ".card { color: blue }"),
    ]);
    let css_urls = Arc::default();
    let code = bundle(&app, "src/entry.js", vec![dev_assets(&app, &css_urls)])
        .await
        .unwrap();
    let src = app.dir.join("src");
    assert!(
        code.contains("\"hello raw\""),
        "?raw exports the text:\n{code}"
    );
    assert!(
        code.contains(&format!(
            "\"/@oj-start/fs{}\"",
            src.join("logo.png").display()
        )),
        "{code}"
    );
    assert!(
        code.contains("\"data:image/png;base64,ZG90\""),
        "?inline is a data URI:\n{code}"
    );
    // Vite's fileToDevUrl (plugins/asset.ts): "if is svg and it's inlined
    // in build, also inline it in dev", so a small svg is svgToDataURL's
    // form; `no-inline` and a file over `assetsInlineLimit` keep the url.
    assert!(
        code.contains("\"data:image/svg+xml,%3csvg/%3e\""),
        "a small svg is inlined in dev, as in the build:\n{code}"
    );
    assert!(
        code.contains(&format!(
            "\"/@oj-start/fs{}\"",
            src.join("icon.svg").display()
        )),
        "`?no-inline` keeps the served url:\n{code}"
    );
    assert!(
        code.contains(&format!(
            "\"/@oj-start/fs{}\"",
            src.join("sprite.svg").display()
        )),
        "an svg over the inline limit keeps the served url:\n{code}"
    );
    let rel = src
        .join("w.js")
        .strip_prefix(&app.dir)
        .unwrap()
        .display()
        .to_string();
    assert!(
        code.contains(&format!("\"/{rel}?worker_file&type=module\"")),
        "a dev worker URL is its dev-pipeline URL with Vite's worker_file query:\n{code}"
    );
    assert!(
        !code.contains("color: red"),
        "a plain sheet is linked, never inlined:\n{code}"
    );
    let linked = css_urls.lock().unwrap().urls();
    assert_eq!(linked.len(), 2, "both sheets are linked: {linked:?}");
    assert!(
        code.contains("card"),
        "a CSS module exports its class map:\n{code}"
    );
}

/// Sheets in import order, a CSS module (compiled, so slower to load) before
/// plain ones, and one imported through a module imported first.
const ORDERED_SHEETS: &[(&str, &str)] = &[
    (
        "src/entry.js",
        r#"import "./first.js";
import a from "./a.module.css";
import b from "./b.module.css";
import "./c.css";
import "./d.css";
console.log(a.a, b.b);
"#,
    ),
    ("src/first.js", r#"import "./e.css";"#),
    ("src/a.module.css", ".a { color: red }"),
    ("src/b.module.css", ".b { color: red }"),
    ("src/c.css", ".c { color: red }"),
    ("src/d.css", ".d { color: red }"),
    ("src/e.css", ".e { color: red }"),
];

/// Each sheet's file name stem, in `urls` order.
fn sheet_names(urls: &[String]) -> Vec<String> {
    urls.iter()
        .map(|u| {
            let file = u.rsplit('/').next().unwrap();
            file.split(['.', '-']).next().unwrap().to_string()
        })
        .collect()
}

// Loads finish in any order (rolldown runs them concurrently); the links
// follow the bundle's execution order, where Vite's client injects them.
#[tokio::test(flavor = "multi_thread")]
async fn dev_sheets_link_in_execution_order() {
    let app = App::new(ORDERED_SHEETS);
    let css_urls: Arc<Mutex<LinkedSheets>> = Arc::default();
    let out = bundle_output(&app, "src/entry.js", vec![dev_assets(&app, &css_urls)])
        .await
        .unwrap();
    let linked = css_urls.lock().unwrap().in_bundle_order(&out);
    assert_eq!(
        sheet_names(&linked),
        ["e", "a", "b", "c", "d"],
        "{linked:?}"
    );
}

// A chunk runs after the chunks it imports and before the ones it loads
// lazily, so its sheets do too: index.css is imported first, but theme.css
// sits in the vendor chunk the entry imports, as Vite links them.
#[tokio::test(flavor = "multi_thread")]
async fn split_sheets_link_in_chunk_execution_order() {
    use rolldown_common::{
        CodeSplittingMode, ManualCodeSplittingOptions, MatchGroup, MatchGroupName, MatchGroupTest,
    };
    let app = App::new(&[
        (
            "src/entry.js",
            r#"import "./index.css";
import { lib } from "./vendor/lib.js";
lib();
import("./lazy.js");
"#,
        ),
        ("src/index.css", ".index { color: red }"),
        (
            "src/vendor/lib.js",
            r#"import "./theme.css";
export const lib = () => {};
"#,
        ),
        ("src/vendor/theme.css", ".theme { color: red }"),
        ("src/lazy.js", r#"import "./lazy.css";"#),
        ("src/lazy.css", ".lazy { color: red }"),
    ]);
    let vendor = CodeSplittingMode::Advanced(ManualCodeSplittingOptions {
        groups: Some(vec![MatchGroup {
            name: MatchGroupName::Static("vendor".into()),
            test: Some(MatchGroupTest::Regex(
                rolldown_utils::js_regex::HybridRegex::new("vendor").unwrap(),
            )),
            ..Default::default()
        }]),
        ..Default::default()
    });
    let css_urls: Arc<Mutex<LinkedSheets>> = Arc::default();
    let out = bundle_split(
        &app,
        "src/entry.js",
        vec![dev_assets(&app, &css_urls)],
        Some(vendor),
    )
    .await
    .unwrap();
    let chunks = out
        .iter()
        .filter(|o| matches!(o, rolldown_common::Output::Chunk(_)))
        .count();
    assert_eq!(chunks, 3, "entry, vendor and lazy chunks");
    let linked = css_urls.lock().unwrap().in_bundle_order(&out);
    assert_eq!(
        sheet_names(&linked),
        ["theme", "index", "lazy"],
        "{linked:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn built_sheets_link_in_execution_order() {
    let app = App::new(ORDERED_SHEETS);
    let start = app.start();
    let styles = Arc::new(Styles::new(&start));
    let emitter = Arc::new(Emitter::new(
        &app.dir.join("dist/client"),
        "/",
        Arc::clone(&styles),
    ));
    let plugin = Pluginable::new_shared(StartAssetsPlugin::new(
        &app.dir,
        styles,
        AssetMode::Build {
            emitter: Arc::clone(&emitter),
            server: false,
            worker_chain: Vec::new(),
        },
    ));
    let out = bundle_output(&app, "src/entry.js", vec![plugin])
        .await
        .unwrap();
    emitter.link_sheets(&out, true);
    let linked = emitter.css_urls();
    // One sheet per chunk, named after it (Vite's css-post), its modules'
    // CSS in the bundle's execution order: e (first.js's), the two CSS
    // modules, c, d.
    assert_eq!(sheet_names(&linked), ["entry"], "{linked:?}");
    let sheet = std::fs::read_to_string(
        app.dir
            .join("dist/client")
            .join(linked[0].trim_start_matches('/')),
    )
    .unwrap();
    let at = |rule: &str| {
        sheet
            .find(rule)
            .unwrap_or_else(|| panic!("{rule} in {sheet}"))
    };
    let (e, c, d) = (at(".e"), at(".c"), at(".d"));
    assert!(e < c && c < d, "{sheet}");
    // The sheet is minified whole, as Vite's finalizeCss minifies it, so
    // rules with one declaration merge into one selector list: the two CSS
    // modules' selectors sit between e's and c's in it.
    let (a, b) = (at("._a_"), at("._b_"));
    assert!(
        e < a && a < b && b < c,
        "the two CSS modules' rules sit between e and c: {sheet}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_emits_assets_once_by_content_hash() {
    // Over `build.assetsInlineLimit`, so the files are emitted (a smaller
    // asset inlines as its data URL, as under Vite).
    let same_bytes = "same-bytes".repeat(500);
    let font = "font".repeat(1200);
    let app = App::new(&[
        (
            "src/entry.js",
            r#"import a from "./logo.png";
import b from "./copy.png?url";
import "./style.css";
console.log(a, b);
"#,
        ),
        ("src/logo.png", same_bytes.as_str()),
        ("src/copy.png", same_bytes.as_str()),
        ("src/font.woff2", font.as_str()),
        ("src/style.css", ".a { background: url(./font.woff2) }"),
    ]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let styles = Arc::new(Styles::new(&start));
    let emitter = Arc::new(Emitter::new(&client, "/", Arc::clone(&styles)));
    let plugin = Pluginable::new_shared(StartAssetsPlugin::new(
        &app.dir,
        styles,
        AssetMode::Build {
            emitter: Arc::clone(&emitter),
            server: false,
            worker_chain: Vec::new(),
        },
    ));
    let code = bundle(&app, "src/entry.js", vec![plugin]).await.unwrap();
    let urls: Vec<&str> = code
        .split('"')
        .filter(|s| s.starts_with("/assets/"))
        .collect();
    assert_eq!(urls.len(), 2, "{code}");
    // rolldown keeps one asset for identical sources and names it by the
    // shortest name (`copy` before `logo`). oj writes a URL into a module as
    // it emits, so the order the two modules load in decides: `copy` first
    // gives both imports its file; `logo` first keeps its URL and `copy`,
    // the shorter name, gets a file of its own (see `Emitter::by_source`).
    // Either way the `?url` import is the `copy` file and the hashes agree.
    let (logo, copy) = (urls[0], urls[1]);
    assert!(copy.starts_with("/assets/copy-"), "{code}");
    assert!(logo == copy || logo.starts_with("/assets/logo-"), "{code}");
    assert_eq!(
        &logo[logo.len() - 12..],
        &copy[copy.len() - 12..],
        "same bytes, same hash"
    );
    let css = emitter.sheet_files();
    assert_eq!(css.len(), 1, "{css:?}");
    let sheet = std::fs::read_to_string(client.join(&css[0].1)).unwrap();
    assert!(
        sheet.contains("url(/assets/font-") || sheet.contains("url(\"/assets/font-"),
        "a sheet's url() points at the emitted file:\n{sheet}"
    );
    assert!(std::fs::read_dir(client.join("assets")).unwrap().count() >= 3);
}

/// The bundle the generateBundle hooks read names an emitted file's
/// original file relative to the root, climbing out of it for a
/// dependency's file, as Vite's asset plugin names it
/// (`path.relative(root, file)`): the manifest keys the asset by that
/// name, and by that name alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_emitted_files_original_name_is_root_relative_even_outside_the_root() {
    let app = App::new(&[("src/a.png", "inside")]);
    let outside = app.dir.parent().unwrap().join(format!(
        "oj-start-bundle-outside-{}",
        app.dir.file_name().unwrap().to_string_lossy()
    ));
    std::fs::create_dir_all(outside.join("files")).unwrap();
    std::fs::write(outside.join("files/f.woff2"), "outside").unwrap();
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    emitter.emit(&app.dir.join("src/a.png")).await.unwrap();
    emitter.emit(&outside.join("files/f.woff2")).await.unwrap();
    let mut names: Vec<Vec<String>> = emitter
        .emitted_assets()
        .into_iter()
        .map(|a| a.original_file_names)
        .collect();
    names.sort();
    let _ = std::fs::remove_dir_all(&outside);
    assert_eq!(
        names,
        vec![
            vec![format!(
                "../{}/files/f.woff2",
                outside.file_name().unwrap().to_string_lossy()
            )],
            vec!["src/a.png".to_string()],
        ]
    );
}

/// The bundle the generateBundle hooks read names a chunk's sheet after the
/// chunk's facade, relative to the root (Vite's css-post emits the sheet
/// under getChunkOriginalFileName), and a `?url` sheet after its own
/// absolute path (css-post's `cleanUrl(id)`, which rolldown's manifest keys
/// the row by); a facade-less chunk's sheet has no name.
#[tokio::test(flavor = "multi_thread")]
async fn a_sheets_original_name_is_its_chunks_facade_and_a_url_sheets_its_own_path() {
    let app = App::new(&[
        ("src/about.css", ".about{color:red}"),
        ("src/shared.css", ".shared{color:blue}"),
        ("src/theme.css", ".theme{color:green}"),
    ]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    for name in ["about", "shared"] {
        let path = app.dir.join(format!("src/{name}.css"));
        let css = std::fs::read_to_string(&path).unwrap();
        emitter.css(&path, css, None).await.unwrap();
    }
    let chunk =
        |name: &str, facade: Option<String>, module: &Path| rolldown_common::RollupRenderedChunk {
            name: name.into(),
            is_entry: false,
            is_dynamic_entry: facade.is_some(),
            facade_module_id: facade.map(|f| f.as_str().into()),
            module_ids: vec![module.to_str().unwrap().into()],
            exports: vec![],
            filename: format!("assets/{name}-!~{{000}}~.js").into(),
            modules: rolldown_common::Modules {
                keys: vec![],
                values: vec![],
            },
            imports: vec![],
            dynamic_imports: vec![],
            originate_from: rolldown_common::ChunkIdx::from(0usize),
        };
    let facade = app.dir.join("src/routes/about.tsx");
    let about = chunk(
        "about",
        Some(facade.to_string_lossy().into_owned()),
        &app.dir.join("src/about.css"),
    );
    let about_file = emitter.chunk_sheet(&about, false).await.unwrap().unwrap();
    let shared = chunk("shared", None, &app.dir.join("src/shared.css"));
    let shared_file = emitter.chunk_sheet(&shared, false).await.unwrap().unwrap();
    let theme = app.dir.join("src/theme.css");
    let theme_url = emitter
        .css_asset(&theme, std::fs::read_to_string(&theme).unwrap(), None)
        .await
        .unwrap();
    let theme_file = theme_url.trim_start_matches('/').to_string();
    let origins = emitter.sheet_origins();
    assert_eq!(
        origins.get(&about_file),
        Some(&vec!["src/routes/about.tsx".to_string()])
    );
    assert_eq!(origins.get(&shared_file), None, "{origins:?}");
    assert_eq!(
        origins.get(&theme_file),
        Some(&vec![theme.to_string_lossy().replace('\\', "/")])
    );
    // The hooks' bundle lists them on the sheets' assets (the host adds
    // the sheets' texts to the view, see StartHostPlugin::generate_bundle).
    let view = emitter
        .chunk_sheets()
        .with_sheet_assets(emitter.sheet_assets());
    let (json, _) = crate::build::serialize_bundle_for_hooks(&[], Some(&app.dir), Some(&view));
    let bundle: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        bundle[&about_file]["originalFileNames"],
        serde_json::json!(["src/routes/about.tsx"])
    );
    assert_eq!(
        bundle[&shared_file]["originalFileNames"],
        serde_json::json!([])
    );
    assert_eq!(
        bundle[&theme_file]["originalFileNames"],
        serde_json::json!([theme.to_string_lossy().replace('\\', "/")])
    );
}

/// A sheet or asset a generateBundle hook re-emitted under a new name keeps
/// its place in the modules' records under the new name (a record already
/// naming it drops the old one): where the manifest lists it is the hooks'
/// own order, which the manifest reads from the chunks' metadata.
#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_file_keeps_its_place_in_a_modules_records() {
    let app = App::new(&[
        ("src/a.css", ".a{color:red}"),
        ("src/b.png", "b"),
        ("src/c.png", "c"),
    ]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    let a = emitter.emit(&app.dir.join("src/a.css")).await.unwrap();
    let b = emitter.emit(&app.dir.join("src/b.png")).await.unwrap();
    let c = emitter.emit(&app.dir.join("src/c.png")).await.unwrap();
    for url in [&a, &b, &c] {
        emitter.note_module_asset("/app/src/root.tsx", url);
    }
    let file = |url: &str| url.trim_start_matches('/').to_string();
    assert_eq!(
        emitter.assets_of_modules(["/app/src/root.tsx"]),
        vec![file(&a), file(&b), file(&c)]
    );
    emitter.rename_sheet(&file(&a), "assets/a-renamed.css", ".a{color:red}.x{}");
    assert_eq!(
        emitter.assets_of_modules(["/app/src/root.tsx"]),
        vec!["assets/a-renamed.css".to_string(), file(&b), file(&c)]
    );
    emitter.rename_asset(&file(&b), &file(&c));
    assert_eq!(
        emitter.assets_of_modules(["/app/src/root.tsx"]),
        vec!["assets/a-renamed.css".to_string(), file(&c)]
    );
}

/// The manifest lists a chunk's `css` and `assets` as the generateBundle
/// hooks left the chunk's `importedCss` and `importedAssets` when Vite's
/// manifest plugin read them (the host hands the Sets back as arrays, the
/// plugin host plugin records them): a sheet a hook re-emitted and re-added
/// ends last, whatever order the emitter wrote the files in. A chunk the
/// hooks left no metadata for lists its records.
#[tokio::test(flavor = "multi_thread")]
async fn the_manifest_lists_a_chunks_css_and_assets_as_the_hooks_left_them() {
    let app = App::new(&[
        ("src/a.css", ".a{color:red}"),
        ("src/b.png", "b"),
        ("src/c.png", "c"),
    ]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    let a = emitter.emit(&app.dir.join("src/a.css")).await.unwrap();
    let b = emitter.emit(&app.dir.join("src/b.png")).await.unwrap();
    let c = emitter.emit(&app.dir.join("src/c.png")).await.unwrap();
    for url in [&a, &b, &c] {
        emitter.note_module_asset("/app/src/root.tsx", url);
    }
    emitter.note_module_asset("/app/src/other.tsx", &c);
    let file = |url: &str| url.trim_start_matches('/').to_string();
    let chunk = |name: &str, module: &str| rolldown_common::OutputChunk {
        immutable: false,
        name: name.into(),
        is_entry: true,
        is_dynamic_entry: false,
        facade_module_id: None,
        module_ids: vec![module.into()],
        exports: vec![],
        filename: format!("assets/{name}-abc12345.js").into(),
        modules: rolldown_common::Modules {
            keys: vec![],
            values: vec![],
        },
        imports: vec![],
        dynamic_imports: vec![],
        code: String::new(),
        map: None,
        sourcemap_filename: None,
        preliminary_filename: format!("assets/{name}-!~{{000}}~.js"),
    };
    let root = chunk("root", "/app/src/root.tsx");
    let other = chunk("other", "/app/src/other.tsx");
    let sheets = emitter.chunk_sheets();
    assert_eq!(sheets.assets_of(&root), vec![file(&a), file(&b), file(&c)]);
    assert_eq!(sheets.of(&root), Vec::<String>::new());
    // The hooks re-emitted the sheet under a new name, deleted the old from
    // the chunk's Set and added the new, and gave the chunk a sheet.
    emitter.set_chunk_metadata(
        root.filename.as_str(),
        vec!["assets/root-abc12345.css".to_string()],
        vec![file(&b), file(&c), "assets/a-renamed.css".to_string()],
    );
    let sheets = emitter.chunk_sheets();
    assert_eq!(
        sheets.assets_of(&root),
        vec![file(&b), file(&c), "assets/a-renamed.css".to_string()]
    );
    assert_eq!(
        sheets.of(&root),
        vec!["assets/root-abc12345.css".to_string()]
    );
    assert_eq!(sheets.assets_of(&other), vec![file(&c)]);
}

/// A server with an output of its own emits a `?url` sheet as compiled,
/// as Vite's server environment emits its own copy, not the replacement
/// the client's hooks made of it: its own hooks replace it, or nothing
/// does. The Node server, served beside the client's files, takes the
/// replacement.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_output_of_its_own_emits_a_sheet_as_compiled_not_as_the_client_renamed_it() {
    let app = App::new(&[("src/g.css", ".g{color:red}")]);
    let start = app.start();
    let styles = Arc::new(Styles::new(&start));
    let client = Emitter::new(&app.dir.join("dist/client"), "/", Arc::clone(&styles));
    let sheet = app.dir.join("src/g.css");
    let raw = client.emit(&sheet).await.unwrap();
    let raw_file = raw.trim_start_matches('/').to_string();
    client.rename_sheet(&raw_file, "assets/g-appended.css", ".g{color:red}\n.x{}");
    // The same emitter asked again (the Node server's bundle): the replacement.
    assert_eq!(client.emit(&sheet).await.unwrap(), "/assets/g-appended.css");
    let server_dir = app.dir.join("dist/server");
    let server =
        Emitter::for_server(&server_dir, "/", Arc::clone(&styles)).sharing_renames(&client);
    let own = server.emit(&sheet).await.unwrap();
    assert_eq!(
        own, raw,
        "the Worker's copy is the compiled sheet under its own hash"
    );
    assert_eq!(
        std::fs::read_to_string(server_dir.join(&raw_file)).unwrap(),
        ".g{color:red}\n"
    );
}

/// The StyleX sheet joins the first stylesheet the client emitted, under the
/// name and link it already has, as the plugin's generateBundle appends it;
/// with none it is the plugin's unlinked `assets/stylex.css`.
#[tokio::test(flavor = "multi_thread")]
async fn late_css_joins_the_first_client_sheet_in_place() {
    let app = App::new(&[
        ("src/a.css", ".a{color:red}"),
        ("src/b.css", ".b{color:blue}"),
    ]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    let a = emitter.emit(&app.dir.join("src/a.css")).await.unwrap();
    let b = emitter.emit(&app.dir.join("src/b.css")).await.unwrap();
    let file = |url: &str| client.join(url.trim_start_matches('/'));
    let before = std::fs::read_to_string(file(&a)).unwrap();
    emitter
        .append_generated_css("stylex.css", ".x1{color:green}")
        .unwrap();

    assert!(
        emitter.css_urls().is_empty(),
        "a sheet emitted as an asset is not a page link, and the late CSS adds none"
    );
    assert_eq!(
        std::fs::read_to_string(file(&a)).unwrap(),
        format!("{before}\n.x1{{color:green}}"),
        "appended after the first sheet"
    );
    assert!(!std::fs::read_to_string(file(&b)).unwrap().contains(".x1"));
    assert!(!client.join("assets/stylex.css").exists());

    let bare = App::new(&[]);
    let bare_client = bare.dir.join("dist/client");
    let emitter = Emitter::new(&bare_client, "/", Arc::new(Styles::new(&bare.start())));
    emitter
        .append_generated_css("stylex.css", ".x1{color:green}")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(bare_client.join("assets/stylex.css")).unwrap(),
        ".x1{color:green}"
    );
    assert!(
        emitter.css_urls().is_empty(),
        "the fallback is linked from nowhere"
    );
}

/// A stylesheet that fails to compile names why and which plugin, as Vite's
/// error does; rolldown alone said only "plugin threw an error".
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_asset_load_says_why() {
    let app = App::new(&[
        ("src/entry.js", "import \"./b.styl\";\n"),
        ("src/b.styl", ".box\n  color red\n"),
    ]);
    let start = app.start();
    let styles = Arc::new(Styles::new(&start));
    let emitter = Arc::new(Emitter::new(
        &app.dir.join("dist/client"),
        "/",
        Arc::clone(&styles),
    ));
    let plugin = Pluginable::new_shared(StartAssetsPlugin::new(
        &app.dir,
        styles,
        AssetMode::Build {
            emitter,
            server: false,
            worker_chain: Vec::new(),
        },
    ));
    let err = bundle(&app, "src/entry.js", vec![plugin])
        .await
        .expect_err("stylus is not installed");
    assert!(
        err.message.contains("is stylus installed?"),
        "{}",
        err.message
    );
    assert!(err.message.contains("[oj:start-assets]"), "{}", err.message);
    // The overlay names the plugin and the module, as Vite's does.
    assert_eq!(err.plugin.as_deref(), Some("oj:start-assets"));
    let id = err.id.clone().unwrap_or_default();
    assert!(id.ends_with("src/b.styl"), "{id:?}");
    assert!(
        err.loc.is_none() && err.frame.is_empty(),
        "a load has no spot"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn node_builtins_become_browser_stubs_unless_a_package_owns_the_name() {
    let app = App::new(&[
        (
            "src/entry.js",
            r#"import { createHmac } from "crypto";
import { AsyncLocalStorage } from "node:async_hooks";
import { EventEmitter } from "events";
console.log(typeof createHmac, new AsyncLocalStorage(), EventEmitter);
"#,
        ),
        (
            "node_modules/events/package.json",
            r#"{"name":"events","main":"index.js"}"#,
        ),
        (
            "node_modules/events/index.js",
            "exports.EventEmitter = class FromNpm {};",
        ),
    ]);
    let code = bundle(
        &app,
        "src/entry.js",
        vec![Pluginable::new_shared(NodeBuiltinShims::new(false))],
    )
    .await
    .unwrap();
    assert!(
        code.contains("has been externalized for browser compatibility"),
        "{code}"
    );
    assert!(
        code.contains("AsyncLocalStorage") && code.contains("getStore()"),
        "the working stand-in:\n{code}"
    );
    assert!(
        code.contains("FromNpm"),
        "the installed `events` package wins:\n{code}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_alias_runs_ahead_and_a_miss_fails_loudly() {
    let app = App::new(&[
        (
            "src/entry.js",
            "import { x } from \"@/lib/x\";\nconsole.log(x);\n",
        ),
        ("src/lib/x.js", "export const x = \"aliased-x\";"),
    ]);
    let alias = |target: &str| {
        Pluginable::new_shared(AppAliasPlugin {
            entries: normalize_alias(&serde_json::json!({ "@": target })),
        })
    };
    let code = bundle(
        &app,
        "src/entry.js",
        vec![alias(&app.dir.join("src").to_string_lossy())],
    )
    .await
    .unwrap();
    assert!(code.contains("aliased-x"), "{code}");
    let missing = bundle(&app, "src/entry.js", vec![alias("/nowhere")]).await;
    assert!(
        missing.is_err(),
        "an alias to nothing never ships a bare import"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unresolved_import_fails_with_vites_error_and_a_frame() {
    let app = App::new(&[(
        "src/typo.js",
        "import { thing } from \"no-such-dep-typo\";\nconsole.log(thing);\n",
    )]);
    let err = bundle(&app, "src/typo.js", Vec::new()).await.unwrap_err();
    assert!(
        err.message
            .contains("Rolldown failed to resolve import \"no-such-dep-typo\""),
        "{}",
        err.message
    );
    assert!(err.message.contains("build.rolldownOptions.external"));
    assert!(
        err.id
            .as_deref()
            .is_some_and(|id| id.ends_with("src/typo.js")),
        "{err:?}"
    );
    assert!(
        err.frame
            .starts_with("  1|  import { thing } from \"no-such-dep-typo\";"),
        "{}",
        err.frame
    );
    assert!(!err.frame.contains("external dependency"));
}

#[tokio::test(flavor = "multi_thread")]
async fn app_code_gets_globs_expanded_and_server_fns_split() {
    let app = App::new(&[
        (
            "src/entry.ts",
            r#"import { getGreeting } from "./server/data";
const pages = import.meta.glob("./pages/*.ts", { eager: true, import: "title" });
console.log(getGreeting, pages);
"#,
        ),
        ("src/pages/a.ts", "export const title = \"page-a\";"),
        ("src/pages/b.ts", "export const title = \"page-b\";"),
        // The factory is the one imported from Start's package (the compiler
        // looks it up by import source; a local function of the name is not
        // one), and the client keeps that import, as Start's output does.
        (
            "src/server/data.ts",
            "import { createServerFn } from \"@tanstack/react-start\";\nexport const getGreeting = createServerFn({ method: \"GET\" }).handler(async () => \"secret-server-only\");\n",
        ),
        (
            "node_modules/@tanstack/react-start/package.json",
            r#"{"name":"@tanstack/react-start","exports":{".":"./index.js","./client-rpc":"./client-rpc.js"}}"#,
        ),
        (
            "node_modules/@tanstack/react-start/index.js",
            "export const createServerFn = () => ({ handler: (fn) => fn });",
        ),
        (
            "node_modules/@tanstack/react-start/client-rpc.js",
            "export const createClientRpc = (id) => ({ rpc: id });",
        ),
    ]);
    let code = bundle(
        &app,
        "src/entry.ts",
        vec![Pluginable::new_shared(StartCodePlugin::new(
            &app.dir,
            CodeTarget::Client,
        ))],
    )
    .await
    .unwrap();
    assert!(code.contains("page-a") && code.contains("page-b"), "{code}");
    let id = oj_compiler::server_fns::server_fn_id("src/server/data.ts", "getGreeting");
    assert!(
        code.contains(&id),
        "the client calls the server fn by id:\n{code}"
    );
    assert!(
        !code.contains("secret-server-only"),
        "the handler never ships to the browser:\n{code}"
    );
}

// An aliased glob (`@/pages/*.ts`) expands through the app's `resolve.alias`
// in a Start bundle, as Vite's toAbsoluteGlob resolves it, not as a path
// under the importer's directory.
#[tokio::test(flavor = "multi_thread")]
async fn an_aliased_glob_expands_through_resolve_alias() {
    let app = App::new(&[
        (
            "src/entry.ts",
            "const pages = import.meta.glob(\"@/pages/*.ts\", { eager: true });\n\
             console.log(Object.values(pages).map((p: any) => p.title));\n",
        ),
        ("src/pages/a.ts", "export const title = \"page-a\";"),
        ("src/pages/b.ts", "export const title = \"page-b\";"),
    ]);
    let alias = normalize_alias(&serde_json::json!({ "@": app.dir.join("src") }));
    let code = bundle(
        &app,
        "src/entry.ts",
        vec![Pluginable::new_shared(
            StartCodePlugin::new(&app.dir, CodeTarget::Client).with_alias(alias),
        )],
    )
    .await
    .unwrap();
    assert!(code.contains("page-a") && code.contains("page-b"), "{code}");
}

#[test]
fn the_test_app_root_is_canonical() {
    let app = App::new(&[]);
    assert_eq!(app.dir, app.dir.canonicalize().unwrap());
    assert!(Path::new(&app.dir).is_absolute());
}

// The top-level `resolve.mainFields` is the client's (a resolved Vite config
// always fills it browser-first); a server bundle takes its own environment's
// list, so a package's `browser` build never reaches the server render.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_bundle_never_takes_a_packages_browser_build() {
    let app = App::new(&[
        (
            "src/entry.js",
            "import { side } from \"dual\";\nconsole.log(side);\n",
        ),
        (
            "node_modules/dual/package.json",
            r#"{"name":"dual","main":"node.js","browser":"browser.js"}"#,
        ),
        (
            "node_modules/dual/node.js",
            "exports.side = \"node-build\";",
        ),
        (
            "node_modules/dual/browser.js",
            "exports.side = \"browser-build\";",
        ),
    ]);
    let mut start = app.start();
    start.config = serde_json::from_value(serde_json::json!({
        "resolve": { "mainFields": ["browser", "module", "jsnext:main", "jsnext"] }
    }))
    .unwrap();
    let run = |main_fields: Option<Vec<String>>, platform| {
        let options = BundlerOptions {
            input: Some(vec![InputItem {
                name: Some("entry".into()),
                import: app.dir.join("src/entry.js").to_string_lossy().into_owned(),
            }]),
            cwd: Some(app.dir.clone()),
            platform: Some(platform),
            format: Some(OutputFormat::Esm),
            resolve: Some(start.resolve_options(&[], main_fields, None)),
            ..Default::default()
        };
        async move {
            let mut bundler = BundlerBuilder::default()
                .with_options(options)
                .build()
                .unwrap();
            let out = bundler.generate().await.unwrap();
            out.assets
                .iter()
                .filter_map(|o| match o {
                    rolldown_common::Output::Chunk(c) => Some(c.code.clone()),
                    _ => None,
                })
                .collect::<String>()
        }
    };
    let server = run(Some(start.server_main_fields()), Platform::Node).await;
    assert!(
        server.contains("node-build") && !server.contains("browser-build"),
        "{server}"
    );
    let client = run(start.client_main_fields(), Platform::Browser).await;
    assert!(
        client.contains("browser-build"),
        "the client keeps its browser build:\n{client}"
    );
}

/// A dep's browser UMD (automation-events, under Tone) `require()`s a helper
/// whose `exports` map has `import` (ESM) and `default` (CJS) builds, as
/// `@babel/runtime` does. Vite resolves a `require()` with `require` in place
/// of `import` (getConditions), so the UMD factory gets the CJS function; the
/// ESM build would hand it a namespace and throw `_createClass is not a
/// function`. An ESM import of the same helper still takes its ESM build.
#[tokio::test(flavor = "multi_thread")]
async fn a_require_call_takes_the_require_build_of_a_dual_package() {
    let app = App::new(&[
        (
            "src/entry.js",
            "import { make } from \"umd-dep\";\nimport helper from \"dual-helper/fn\";\nconsole.log(make(), helper());\n",
        ),
        (
            "node_modules/umd-dep/package.json",
            r#"{"name":"umd-dep","main":"node.js","module":"esm.js","browser":"umd.js"}"#,
        ),
        ("node_modules/umd-dep/node.js", "exports.make = () => \"umd-dep-node\";"),
        ("node_modules/umd-dep/esm.js", "export const make = () => \"umd-dep-esm\";"),
        (
            "node_modules/umd-dep/umd.js",
            r#"(function (global, factory) {
  typeof exports === "object" && typeof module !== "undefined" ? factory(exports, require("dual-helper/fn")) :
  factory(global.umdDep = {}, global.helper);
})(this, function (exports, helper) {
  exports.make = function () { return helper(); };
});
"#,
        ),
        (
            "node_modules/dual-helper/package.json",
            r#"{"name":"dual-helper","exports":{"./fn":{"node":"./fn.cjs","import":"./fn.mjs","default":"./fn.cjs"}}}"#,
        ),
        (
            "node_modules/dual-helper/fn.cjs",
            "function fn() { return \"helper-cjs-build\"; }\nmodule.exports = fn, module.exports.__esModule = true, module.exports[\"default\"] = module.exports;\n",
        ),
        (
            "node_modules/dual-helper/fn.mjs",
            "export default function fn() { return \"helper-esm-build\"; }\n",
        ),
    ]);
    let mut start = app.start();
    start.config = serde_json::from_value(serde_json::json!({
        "resolve": { "mainFields": ["browser", "module", "jsnext:main", "jsnext"] }
    }))
    .unwrap();
    let options = BundlerOptions {
        input: Some(vec![InputItem {
            name: Some("entry".into()),
            import: app.dir.join("src/entry.js").to_string_lossy().into_owned(),
        }]),
        cwd: Some(app.dir.clone()),
        platform: Some(Platform::Browser),
        format: Some(OutputFormat::Esm),
        resolve: Some(start.resolve_options(
            &[],
            start.client_main_fields(),
            Some(start.client_conditions()),
        )),
        ..Default::default()
    };
    let mut bundler = BundlerBuilder::default()
        .with_options(options)
        .build()
        .unwrap();
    let out = bundler.generate().await.unwrap();
    let code: String = out
        .assets
        .iter()
        .filter_map(|o| match o {
            rolldown_common::Output::Chunk(c) => Some(c.code.clone()),
            _ => None,
        })
        .collect();
    assert!(
        code.contains("umdDep") && !code.contains("umd-dep-esm"),
        "the client takes the dep's browser build, as Vite does:\n{code}"
    );
    assert!(
        code.contains("helper-cjs-build"),
        "the require() took the helper's ESM build:\n{code}"
    );
    assert!(
        code.contains("helper-esm-build"),
        "the ESM import keeps the helper's ESM build:\n{code}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn environment_functions_compile_per_bundle_in_app_and_dep_code() {
    // A dep compiled the same way: TanStack's own packages call the factories.
    let app = App::new(&[
        (
            "src/entry.ts",
            "import { who, secret } from \"./env\";\nimport { router } from \"tanstack-dep\";\nconsole.log(who(), secret, router());\n",
        ),
        (
            "src/env.ts",
            "import { createIsomorphicFn, createServerOnlyFn } from \"@tanstack/start-fn-stubs\";\nexport const who = createIsomorphicFn().server(() => \"app-server-side\").client(() => \"app-client-side\");\nexport const secret = createServerOnlyFn(() => \"app-server-only\");\n",
        ),
        (
            "node_modules/tanstack-dep/package.json",
            r#"{"name":"tanstack-dep","type":"module","main":"index.js"}"#,
        ),
        (
            "node_modules/tanstack-dep/index.js",
            "import { createIsomorphicFn } from \"@tanstack/start-fn-stubs\";\nexport const router = createIsomorphicFn().client(() => \"dep-client-side\").server(() => \"dep-server-side\");\n",
        ),
        (
            "node_modules/@tanstack/start-fn-stubs/package.json",
            r#"{"name":"@tanstack/start-fn-stubs","type":"module","main":"index.js"}"#,
        ),
        (
            "node_modules/@tanstack/start-fn-stubs/index.js",
            "export const createIsomorphicFn = () => ({});\nexport const createServerOnlyFn = (f) => f;\n",
        ),
    ]);
    let build = |target: CodeTarget| {
        bundle(
            &app,
            "src/entry.ts",
            vec![Pluginable::new_shared(StartCodePlugin::new(
                &app.dir, target,
            ))],
        )
    };
    let client = build(CodeTarget::Client).await.unwrap();
    for gone in ["app-server-side", "app-server-only", "dep-server-side"] {
        assert!(
            !client.contains(gone),
            "{gone} in the client bundle:\n{client}"
        );
    }
    for kept in [
        "app-client-side",
        "dep-client-side",
        "can only be called on the server!",
    ] {
        assert!(
            client.contains(kept),
            "{kept} missing from the client bundle:\n{client}"
        );
    }
    let server = build(CodeTarget::Server).await.unwrap();
    for gone in ["app-client-side", "dep-client-side"] {
        assert!(
            !server.contains(gone),
            "{gone} in the server bundle:\n{server}"
        );
    }
    for kept in ["app-server-side", "app-server-only", "dep-server-side"] {
        assert!(
            server.contains(kept),
            "{kept} missing from the server bundle:\n{server}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_sides_imports_leave_the_bundle() {
    // Plain JS has no TypeScript import elision: the unused import stays
    // unless the env-fn compile drops it, as TanStack's dead-code pass does.
    let app = App::new(&[
        ("src/entry.ts", "import { who } from \"./env\";\nconsole.log(who());\n"),
        (
            "src/env.js",
            "import { createIsomorphicFn } from \"@tanstack/start-fn-stubs\";\nimport { db } from \"./db\";\nexport const who = createIsomorphicFn().server(() => db.q()).client(() => \"client-side\");\n",
        ),
        (
            "src/db.ts",
            "import net from \"node:net\";\nconsole.log(\"db-module\", net);\nexport const db = { q: () => 1 };\n",
        ),
        (
            "node_modules/@tanstack/start-fn-stubs/package.json",
            r#"{"name":"@tanstack/start-fn-stubs","type":"module","main":"index.js"}"#,
        ),
        (
            "node_modules/@tanstack/start-fn-stubs/index.js",
            "export const createIsomorphicFn = () => ({});\n",
        ),
    ]);
    let client = bundle(
        &app,
        "src/entry.ts",
        vec![Pluginable::new_shared(StartCodePlugin::new(
            &app.dir,
            CodeTarget::Client,
        ))],
    )
    .await
    .unwrap_or_else(|e| panic!("the client bundle: {}", e.message));
    assert!(client.contains("client-side"), "{client}");
    assert!(
        !client.contains("db-module"),
        "the server side's import in the client bundle:\n{client}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_factory_reexported_by_app_modules_compiles() {
    // TanStack follows an import through the modules that re-export it.
    let app = App::new(&[
        (
            "src/entry.ts",
            "import { who } from \"./env\";\nconsole.log(who());\n",
        ),
        (
            "src/env.ts",
            "import { createIsomorphicFn } from \"./lib/start\";\nexport const who = createIsomorphicFn().server(() => \"server-side\").client(() => \"client-side\");\n",
        ),
        ("src/lib/start.ts", "export * from \"./inner\";\n"),
        (
            "src/lib/inner.ts",
            "export { createIsomorphicFn } from \"@tanstack/start-fn-stubs\";\n",
        ),
        (
            "node_modules/@tanstack/start-fn-stubs/package.json",
            r#"{"name":"@tanstack/start-fn-stubs","type":"module","main":"index.js"}"#,
        ),
        (
            "node_modules/@tanstack/start-fn-stubs/index.js",
            "export const createIsomorphicFn = () => ({});\n",
        ),
    ]);
    let client = bundle(
        &app,
        "src/entry.ts",
        vec![Pluginable::new_shared(StartCodePlugin::new(
            &app.dir,
            CodeTarget::Client,
        ))],
    )
    .await
    .unwrap_or_else(|e| panic!("the client bundle: {}", e.message));
    assert!(client.contains("client-side"), "{client}");
    assert!(!client.contains("server-side"), "{client}");
}

/// Vite's bundleWorkerEntry: a worker a worker imports bundles under the
/// importer's chain, and a worker reached again through its own chain fails
/// naming it (it would otherwise wait on its own unfinished bundle).
#[tokio::test(flavor = "multi_thread")]
async fn nested_workers_carry_the_chain_and_a_cycle_fails() {
    let app = App::new(&[("src/a.js", ""), ("src/b.js", "")]);
    let start = app.start();
    let styles = Arc::new(Styles::new(&start));
    let emitter = Arc::new(Emitter::new(
        &app.dir.join("dist/client"),
        "/",
        Arc::clone(&styles),
    ));
    let (a, b) = (app.dir.join("src/a.js"), app.dir.join("src/b.js"));
    let chains: Arc<Mutex<Vec<Vec<PathBuf>>>> = Arc::default();
    let weak = Arc::downgrade(&emitter);
    let seen = Arc::clone(&chains);
    let next = b.clone();
    emitter.set_worker_bundler(
        Arc::new(move |file: PathBuf, chain: Vec<PathBuf>| {
            seen.lock().unwrap().push(chain.clone());
            let emitter = weak.upgrade().unwrap();
            // a inlines b, b takes a's URL (as the client did).
            let into_b = file != next;
            let import = if into_b {
                next.clone()
            } else {
                chain[0].clone()
            };
            Box::pin(async move {
                if into_b {
                    emitter.worker_code(&import, &chain).await?;
                } else {
                    emitter.worker(&import, &chain).await?;
                }
                Ok(super::assets::WorkerBundle {
                    code: String::new(),
                    file_name: "w.js".into(),
                    ..Default::default()
                })
            })
        }),
        false,
    );
    let err = match emitter.worker(&a, &[]).await {
        Ok(_) => panic!("a circular worker import bundled"),
        Err(e) => e,
    };
    assert_eq!(
        err,
        "Circular worker imports detected. Vite does not support it. Import chain: src/a.js -> src/b.js -> src/a.js"
    );
    assert_eq!(
        *chains.lock().unwrap(),
        vec![vec![a.clone()], vec![a.clone(), b.clone()]],
        "each bundle sees its importers, then itself"
    );
}

/// Two workers importing each other, both imported by the client: each
/// bundle runs under its own chain (Vite shares only finished bundles), so
/// both fail naming the cycle instead of waiting on each other.
#[tokio::test(flavor = "multi_thread")]
async fn a_cycle_between_two_client_workers_fails_both() {
    let app = App::new(&[("src/a.js", ""), ("src/b.js", "")]);
    let start = app.start();
    let styles = Arc::new(Styles::new(&start));
    let emitter = Arc::new(Emitter::new(
        &app.dir.join("dist/client"),
        "/",
        Arc::clone(&styles),
    ));
    let (a, b) = (app.dir.join("src/a.js"), app.dir.join("src/b.js"));
    // Both client-started bundles are in flight before either imports.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let weak = Arc::downgrade(&emitter);
    let (a2, b2) = (a.clone(), b.clone());
    emitter.set_worker_bundler(
        Arc::new(move |file: PathBuf, chain: Vec<PathBuf>| {
            let emitter = weak.upgrade().unwrap();
            let import = if file == a2 { b2.clone() } else { a2.clone() };
            let barrier = Arc::clone(&barrier);
            Box::pin(async move {
                if chain.len() == 1 {
                    barrier.wait().await;
                }
                emitter.worker(&import, &chain).await?;
                Ok(super::assets::WorkerBundle {
                    code: String::new(),
                    file_name: "w.js".into(),
                    ..Default::default()
                })
            })
        }),
        false,
    );
    let (ra, rb) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(emitter.worker(&a, &[]), emitter.worker(&b, &[]))
    })
    .await
    .expect("the two bundles wait on each other");
    let cycle = "Circular worker imports detected. Vite does not support it. Import chain: ";
    assert_eq!(
        ra.unwrap_err(),
        format!("{cycle}src/a.js -> src/b.js -> src/a.js")
    );
    assert_eq!(
        rb.unwrap_err(),
        format!("{cycle}src/b.js -> src/a.js -> src/b.js")
    );
}

/// A server output of its own (a Worker environment that emits assets)
/// takes over the client's worker bundles its modules reference, files and
/// all, as Vite's worker plugin emits them in every environment whose bundle
/// keeps the referencing module live; a worker no server module references
/// stays the client's alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_output_takes_over_the_clients_live_worker_bundles() {
    let app = App::new(&[("src/w.js", ""), ("src/x.js", ""), ("src/n.js", "")]);
    let start = app.start();
    let styles = Arc::new(Styles::new(&start));
    let client_dir = app.dir.join("dist/client");
    let client = Arc::new(Emitter::new(&client_dir, "/", Arc::clone(&styles)));
    let (w, x, n) = (
        app.dir.join("src/w.js"),
        app.dir.join("src/x.js"),
        app.dir.join("src/n.js"),
    );
    let names = [(w.clone(), "w"), (x.clone(), "x"), (n.clone(), "n")];
    client.set_worker_bundler(
        Arc::new(move |file: PathBuf, _chain: Vec<PathBuf>| {
            let name = names
                .iter()
                .find(|(p, _)| *p == file)
                .map_or("?", |(_, n)| n);
            Box::pin(async move {
                Ok(super::assets::WorkerBundle {
                    code: format!("// {name}"),
                    file_name: format!("assets/{name}-HASH.js"),
                    files: vec![format!("assets/{name}-HASH.js.map")],
                    // w spawns n: n's URL is among w's module assets.
                    assets: if name == "w" {
                        vec!["assets/n-HASH.js".into()]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                })
            })
        }),
        true,
    );
    // The bundler writes a worker's other files itself; its map here.
    std::fs::create_dir_all(client_dir.join("assets")).unwrap();
    for name in ["w", "x", "n"] {
        std::fs::write(client_dir.join(format!("assets/{name}-HASH.js.map")), "{}").unwrap();
    }
    let w_url = client.worker(&w, &[]).await.unwrap();
    let x_url = client.worker(&x, &[]).await.unwrap();
    client.worker(&n, std::slice::from_ref(&w)).await.unwrap();
    let spawn = app.dir.join("src/spawn.js").display().to_string();
    let other = app.dir.join("src/other.js").display().to_string();
    client.note_module_asset(&spawn, &w_url);
    client.note_module_asset(&other, &x_url);

    let server_dir = app.dir.join("dist/server");
    let server = Emitter::for_server(&server_dir, "/", Arc::clone(&styles));
    let entry = app.dir.join("src/entry.js").display().to_string();
    let written = server
        .adopt_live_workers(&client, &[entry.as_str(), spawn.as_str()])
        .unwrap();
    let w_files = [
        "assets/n-HASH.js".to_string(),
        "assets/n-HASH.js.map".to_string(),
        "assets/w-HASH.js".to_string(),
        "assets/w-HASH.js.map".to_string(),
    ];
    assert_eq!(
        written, w_files,
        "the worker spawn.js references, with its map and the worker it spawns; not other.js's"
    );
    assert_eq!(
        std::fs::read_to_string(server_dir.join("assets/w-HASH.js")).unwrap(),
        "// w"
    );
    assert!(!server_dir.join("assets/x-HASH.js").exists());
    let listed: Vec<String> = server
        .emitted_assets()
        .into_iter()
        .map(|a| a.file)
        .collect();
    assert_eq!(
        listed, w_files,
        "the server bundle's hooks see the files as its assets"
    );
    let live: Vec<String> = client
        .live_worker_bundles(&[spawn.as_str()])
        .into_iter()
        .map(|b| b.file_name)
        .collect();
    assert_eq!(
        live,
        vec![
            "assets/w-HASH.js".to_string(),
            "assets/n-HASH.js".to_string()
        ],
        "the manifest's rows follow the same set, in the order the bundles finished"
    );
    // A second bundle over the same modules copies nothing again.
    assert!(server
        .adopt_live_workers(&client, &[spawn.as_str()])
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stylex_compiles_app_modules_and_loads_its_runtime() {
    let app = App::new(&[
        (
            "src/entry.ts",
            "import * as stylex from \"@stylexjs/stylex\";\n\
             import \"virtual:stylex:runtime\";\n\
             const styles = stylex.create({ a: { color: \"olive\" } });\n\
             export const c = stylex.props(styles.a).className;\n",
        ),
        (
            "node_modules/@stylexjs/stylex/package.json",
            r#"{"name":"@stylexjs/stylex","main":"index.js"}"#,
        ),
        (
            "node_modules/@stylexjs/stylex/index.js",
            "export const create = () => { throw new Error(\"uncompiled\"); };\n",
        ),
    ]);
    let plugin = std::sync::Arc::new(
        oj_stylex::plugin::StylexPlugin::new(&serde_json::json!({}), &app.dir, false, false)
            .unwrap(),
    );
    let code = bundle(
        &app,
        "src/entry.ts",
        vec![crate::stylex_plugin::transform(&plugin)],
    )
    .await
    .unwrap();
    assert!(
        !code.contains("uncompiled"),
        "stylex.create compiled away:\n{code}"
    );
    assert!(
        code.contains("__stylex_virtual__"),
        "the runtime module loaded:\n{code}"
    );
    let sheet = plugin.stylesheet().unwrap().expect("the module's rules");
    assert!(sheet.contains("color:olive"), "{sheet}");
    let class = sheet.trim_start_matches('.').split('{').next().unwrap();
    assert!(code.contains(class), "the bundle uses {class}:\n{code}");
}

const SLOT_SPIES: &str = r#"import { appendFileSync } from "node:fs";
const record = (name) => function (code, id) {
  if (!/\.(scss|css)(\?|$)/.test(id)) return null;
  const kind = code.includes("$c")
    ? "source"
    : /export (default|const|\{)|^$/.test(code) || code.startsWith("import")
      ? "js"
      : /\.m[\s{]/.test(code) || !id.includes(".module.")
        ? "css"
        : "css-scoped";
  appendFileSync(__SEEN__, `${this.environment?.name} ${name} ${id.slice(id.lastIndexOf("/") + 1)} ${kind}\n`);
  return null;
};
const spy = (name, enforce) => ({ name, enforce, transform: record(name) });
const virtualCss = {
  name: "virtual-css",
  resolveId(id) { if (id === "virtual:theme.css") return "\0virtual:theme.css"; },
  load(id) { if (id === "\0virtual:theme.css") return ".from-plugin { color: rebeccapurple; }\n"; },
};
export default [spy("post", "post"), spy("normal"), spy("pre", "pre"), virtualCss];
"#;

/// What the spies record in the client bundle of a Start app importing a
/// Sass sheet, an `?inline` one, a CSS module and a sheet a plugin serves,
/// in `command`; and the stylesheets a build emits.
async fn client_slot_records(command: super::Command) -> (Vec<String>, String) {
    // Outside the app, beside it.
    let seen = std::env::temp_dir().join(format!(
        "oj-start-slots-{}-{command:?}.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&seen);
    let spies = SLOT_SPIES.replace(
        "__SEEN__",
        &serde_json::to_string(&seen.display().to_string()).unwrap(),
    );
    let app = App::new(&[
        ("package.json", r#"{"name":"start-slots","type":"module"}"#),
        ("src/a.scss", "$c: red;\n.a { color: $c; }\n"),
        ("src/b.scss", "$c: blue;\n.b { color: $c; }\n"),
        ("src/m.module.css", ".m { color: teal; }\n"),
        ("src/u.scss", "$c: green;\n.u { color: $c; }\n"),
        (
            "src/entry.js",
            "import \"./a.scss\";\nimport b from \"./b.scss?inline\";\nimport m from \"./m.module.css\";\nimport \"virtual:theme.css\";\nimport u from \"./u.scss?url\";\nconsole.log(b, m.m, u);\n",
        ),
        ("oj.plugins.mjs", &spies),
    ]);
    let start = super::StartConfig {
        command,
        ..app.start()
    };
    let host = super::hosts::spawn(&start, None, "client")
        .await
        .unwrap()
        .expect("the app's plugins");
    let styles = Arc::new(Styles::new(&start));
    let mode = match command {
        super::Command::Serve => AssetMode::Dev {
            css_urls: Arc::default(),
            state: Arc::new(DevStyleState::default()),
            url_base: String::new(),
        },
        super::Command::Build => AssetMode::Build {
            emitter: Arc::new(Emitter::new(
                &app.dir.join("dist/client"),
                "/",
                Arc::clone(&styles),
            )),
            server: false,
            worker_chain: Vec::new(),
        },
    };
    let plugins = vec![
        Pluginable::new_shared(super::host::StartHostPlugin::new(
            Arc::clone(&host.host),
            host.ctx.clone(),
            &host.facts,
            command,
            &app.dir,
            Arc::new(crate::build::EmitState::new(app.dir.clone())),
            start.jsx_config(),
        )),
        Pluginable::new_shared(
            StartAssetsPlugin::new(&app.dir, styles, mode).with_plugins(Some(host.host)),
        ),
    ];
    bundle(&app, "src/entry.js", plugins).await.unwrap();
    let css = std::fs::read_dir(app.dir.join("dist/client/assets"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "css"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect::<String>();
    let text = std::fs::read_to_string(&seen).expect("the spies ran");
    let _ = std::fs::remove_file(&seen);
    let seen = text;
    let mut seen: Vec<String> = seen.lines().map(str::to_string).collect();
    seen.sort_unstable();
    (seen, css)
}

/// The client environment's lines Vite 8.3.5 records for this app under
/// TanStack Start, in dev and in the build: each sheet once through each slot,
/// "pre" plugins on the source, "normal" ones on the CSS (a module's classes
/// scoped), "post" ones on the module standing in for it. A `?url` import is
/// JS to every plugin; the build compiles its sheet as `?transform-only`
/// ([`VITE_CLIENT_BUILD_URL_SLOTS`]).
const VITE_CLIENT_SLOTS: [&str; 15] = [
    "client normal \0virtual:theme.css css",
    "client normal a.scss css",
    "client normal b.scss?inline css",
    "client normal m.module.css css-scoped",
    "client post \0virtual:theme.css js",
    "client post a.scss js",
    "client post b.scss?inline js",
    "client post m.module.css js",
    "client pre \0virtual:theme.css css",
    "client pre a.scss source",
    "client pre b.scss?inline source",
    "client pre m.module.css css",
    "client normal u.scss?url js",
    "client post u.scss?url js",
    "client pre u.scss?url js",
];

const VITE_CLIENT_BUILD_URL_SLOTS: [&str; 3] = [
    "client normal u.scss?transform-only css",
    "client post u.scss?transform-only js",
    "client pre u.scss?transform-only source",
];

fn sorted(lines: &[&[&str]]) -> Vec<String> {
    let mut all: Vec<String> = lines
        .iter()
        .flat_map(|l| l.iter().map(|s| s.to_string()))
        .collect();
    all.sort_unstable();
    all
}

#[tokio::test(flavor = "multi_thread")]
async fn stylesheet_transforms_run_in_vites_slots_in_the_client_build() {
    let (seen, css) = client_slot_records(super::Command::Build).await;
    assert_eq!(
        seen,
        sorted(&[&VITE_CLIENT_SLOTS, &VITE_CLIENT_BUILD_URL_SLOTS])
    );
    // Vite ships the plugin-served sheet with the client's CSS, and the
    // `?url` one compiled.
    assert!(css.contains(".from-plugin{color:#639}"), "{css}");
    assert!(css.contains(".u{color:green}"), "{css}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stylesheet_transforms_run_in_vites_slots_in_the_client_dev_bundle() {
    assert_eq!(
        client_slot_records(super::Command::Serve).await.0,
        sorted(&[&VITE_CLIENT_SLOTS])
    );
}

/// CSS a plugin hands vite:css-post for a module (UnoCSS's layers) takes the
/// module's place: in its chunk's sheet when a chunk holds the module, else
/// as a linked sheet of its own; CSS for no module is linked as its own.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_css_takes_the_place_of_its_modules_sheet() {
    let app = App::new(&[("src/a.css", ".a{color:red}")]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    let placeholder = app.dir.join("src/__uno.css");
    let a = emitter.emit(&app.dir.join("src/a.css")).await.unwrap();
    // The placeholder's sheet waits for a chunk that never comes (no bundle
    // runs here): the plugin's CSS stands in as a sheet of its own.
    emitter
        .css(&placeholder, "#--unocss--{layer:__ALL__}".into(), None)
        .await
        .unwrap();
    emitter
        .plugin_css(&placeholder.display().to_string(), ".p-4{padding:1rem}")
        .unwrap();
    emitter.plugin_css("", ".late{margin:1px}").unwrap();

    let urls = emitter.css_urls();
    assert_eq!(urls.len(), 2, "{urls:?}");
    assert!(
        !urls.contains(&a),
        "a sheet emitted as an asset is not linked"
    );
    let file = |url: &str| client.join(url.trim_start_matches('/'));
    assert!(std::fs::read_to_string(file(&urls[0]))
        .unwrap()
        .contains(".p-4{padding:1rem}"));
    assert!(std::fs::read_to_string(file(&urls[1]))
        .unwrap()
        .contains(".late{margin:1px}"));
}

/// A sheet the dev bundle ran through the plugins serves the page's `<link>`
/// until the next bundle or edit, so each plugin sees it once, as in Vite.
#[test]
fn a_dev_sheet_is_kept_until_the_next_bundle_or_edit() {
    let app = App::new(&[("src/a.css", ".a{}")]);
    let styles = Styles::new(&app.start());
    let a = app.dir.join("src/a.css");
    assert_eq!(styles.dev_sheet(&a), None);
    styles.dev_sheets_stale();
    styles.keep_dev_sheet(&a, ".a{color:red}".into(), styles.dev_stamp(), None);
    assert_eq!(styles.dev_sheet(&a).as_deref(), Some(".a{color:red}"));
    assert_eq!(styles.dev_sheet(&app.dir.join("src/b.css")), None);
    styles.dev_sheets_stale();
    assert_eq!(
        styles.dev_sheet(&a),
        None,
        "stale after the next bundle or edit"
    );
}

/// With only a `?url` sheet emitted (`import appCss from "./styles.css?url"`,
/// linked by the app's own `head`), late CSS joins that sheet, the first CSS
/// asset in the bundle, as the StyleX plugin's generateBundle finds it; the
/// page's links stay the app's.
#[tokio::test(flavor = "multi_thread")]
async fn late_css_joins_a_url_sheet_when_nothing_is_linked() {
    let app = App::new(&[("src/styles.css", "body{margin:0}")]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    let url = emitter
        .css_asset(
            &app.dir.join("src/styles.css"),
            "body{margin:0}".into(),
            None,
        )
        .await
        .unwrap();
    assert!(emitter.css_urls().is_empty(), "a ?url sheet is not linked");
    let file = client.join(url.trim_start_matches('/'));
    let before = std::fs::read_to_string(&file).unwrap();
    emitter
        .append_generated_css("stylex.css", ".x1{color:green}")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{before}\n.x1{{color:green}}")
    );
    assert!(
        !client.join("assets/stylex.css").exists(),
        "no separate sheet"
    );
}

/// UnoCSS's placeholder sheet replaced by its generated CSS, then StyleX's
/// late CSS: it joins the generated sheet, the placeholder's file being gone.
#[tokio::test(flavor = "multi_thread")]
async fn late_css_joins_the_sheet_plugin_css_replaced() {
    let app = App::new(&[]);
    let start = app.start();
    let client = app.dir.join("dist/client");
    let emitter = Emitter::new(&client, "/", Arc::new(Styles::new(&start)));
    let placeholder = app.dir.join("src/__uno.css");
    emitter
        .css(&placeholder, "#--unocss--{layer:__ALL__}".into(), None)
        .await
        .unwrap();
    emitter
        .plugin_css(&placeholder.display().to_string(), ".p-4{padding:1rem}")
        .unwrap();
    emitter
        .append_generated_css("stylex.css", ".x1{margin:1px}")
        .unwrap();
    let urls = emitter.css_urls();
    assert_eq!(urls.len(), 1, "{urls:?}");
    let sheet = std::fs::read_to_string(client.join(urls[0].trim_start_matches('/'))).unwrap();
    assert!(
        sheet.contains(".p-4{padding:1rem}") && sheet.ends_with(".x1{margin:1px}"),
        "{sheet}"
    );
}

/// A sheet a plugin serves with no file is current while the plugin loads
/// the same text for it, bundles and edits aside; once the plugin's text
/// grows (UnoCSS's, as modules transform), it compiles again.
#[test]
fn a_served_sheet_is_kept_while_the_plugin_loads_the_same_text() {
    let app = App::new(&[]);
    let styles = Styles::new(&app.start());
    let id = Path::new("\0virtual:theme.css");
    styles.keep_dev_sheet(id, ".t{}".into(), styles.dev_stamp(), Some(".t {}"));
    styles.dev_sheets_stale();
    assert_eq!(
        styles.dev_served_sheet(id, ".t {}").as_deref(),
        Some(".t{}")
    );
    assert_eq!(styles.dev_served_sheet(id, ".t {} .u {}"), None);
    assert_eq!(styles.dev_sheet(id), None, "not a file's sheet");
}

/// How often a plugin's renderStart ran over three bundles (a boot and two
/// edits' rebundles) of a Start client in `command`.
async fn render_starts(command: super::Command) -> usize {
    let seen = std::env::temp_dir().join(format!(
        "oj-start-render-start-{}-{command:?}.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&seen);
    let plugins = format!(
        r#"import fs from "node:fs";
export default [{{
  name: "render-start-spy",
  renderStart() {{ fs.appendFileSync({}, "renderStart\n"); }},
}}];
"#,
        serde_json::to_string(&seen.display().to_string()).unwrap()
    );
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"start-render-start","type":"module"}"#,
        ),
        ("src/entry.js", "console.log(1);\n"),
        ("oj.plugins.mjs", &plugins),
    ]);
    let start = super::StartConfig {
        command,
        ..app.start()
    };
    let host = super::hosts::spawn(&start, None, "client")
        .await
        .unwrap()
        .expect("the app's plugins");
    for edit in 0..3 {
        std::fs::write(
            app.dir.join("src/entry.js"),
            format!("console.log({edit});\n"),
        )
        .unwrap();
        let plugin = super::host::StartHostPlugin::new(
            Arc::clone(&host.host),
            host.ctx.clone(),
            &host.facts,
            command,
            &app.dir,
            Arc::new(crate::build::EmitState::new(app.dir.clone())),
            start.jsx_config(),
        );
        bundle(&app, "src/entry.js", vec![Pluginable::new_shared(plugin)])
            .await
            .unwrap();
    }
    let text = std::fs::read_to_string(&seen).unwrap_or_default();
    let _ = std::fs::remove_file(&seen);
    text.lines().count()
}

/// Vite's dev server runs no output-generation hook: the Start dev bundles,
/// over the dev server's own plugin instances, never call renderStart; the
/// build does, per bundle.
#[tokio::test(flavor = "multi_thread")]
async fn render_start_runs_in_the_build_only() {
    assert_eq!(render_starts(super::Command::Serve).await, 0);
    assert_eq!(render_starts(super::Command::Build).await, 3);
}

/// A route file with a server handler, the route tree importing it, and the
/// entry importing the tree.
fn route_with_a_server_handler() -> App {
    App::new(&[
        ("src/entry.ts", "import { routeTree } from \"./routeTree.gen\";\nconsole.log(routeTree);\n"),
        (
            "src/routeTree.gen.ts",
            "import { Route as HookRoute } from \"./routes/hook\";\nexport const routeTree = [HookRoute];\n",
        ),
        (
            "src/routes/hook.ts",
            "import { createFileRoute } from \"./fake-router\";\n\
             export const Route = createFileRoute(\"/hook\")({\n  \
               server: { handlers: { GET: () => \"server-handler-only\" } },\n  \
               component: () => \"hook-page\",\n});\n",
        ),
        (
            "src/routes/fake-router.ts",
            "export const createFileRoute = (_id: string) => (options: unknown) => options;\n",
        ),
        (
            "node_modules/@tanstack/react-router/package.json",
            r#"{ "name": "@tanstack/react-router", "version": "0.0.0", "type": "module", "main": "index.js" }"#,
        ),
        (
            "node_modules/@tanstack/react-router/index.js",
            "export const lazyRouteComponent = (importer, key) => () => importer().then((m) => m[key]);\n\
             export const lazyFn = (importer, key) => (...args) => importer().then((m) => m[key](...args));\n",
        ),
    ])
}

// Start's client code splitter, run by oj: a route's `server`, `ssr` and
// `headers` options are deleted (`deleteNodes`), its component moves to the
// split module the route imports lazily, and the server bundle keeps the
// handler while splitting the component the same way.
#[tokio::test(flavor = "multi_thread")]
async fn the_client_deletes_server_route_options_and_splits_the_component() {
    let app = route_with_a_server_handler();
    let outputs = bundle_output(
        &app,
        "src/entry.ts",
        vec![Pluginable::new_shared(StartCodePlugin::new(
            &app.dir,
            CodeTarget::Client,
        ))],
    )
    .await
    .unwrap();
    let chunks: Vec<(String, String)> = outputs
        .iter()
        .filter_map(|o| match o {
            rolldown_common::Output::Chunk(c) => Some((c.filename.to_string(), c.code.clone())),
            _ => None,
        })
        .collect();
    let entry = &chunks
        .iter()
        .find(|(name, _)| name.starts_with("entry"))
        .unwrap()
        .1;
    assert!(
        !entry.contains("server-handler-only"),
        "the handler reached the client:\n{entry}"
    );
    assert!(
        entry.contains("tsr-split=component") || entry.contains("import("),
        "{entry}"
    );
    assert!(
        !entry.contains("hook-page"),
        "the component stayed in the route:\n{entry}"
    );
    let split = chunks
        .iter()
        .find(|(name, _)| !name.starts_with("entry"))
        .unwrap_or_else(|| {
            panic!(
                "no split chunk among {:?}",
                chunks.iter().map(|c| &c.0).collect::<Vec<_>>()
            )
        });
    assert!(split.1.contains("hook-page"), "{}", split.1);

    let server = bundle(
        &app,
        "src/entry.ts",
        vec![Pluginable::new_shared(StartCodePlugin::new(
            &app.dir,
            CodeTarget::Server,
        ))],
    )
    .await
    .unwrap();
    assert!(server.contains("server-handler-only"), "{server}");
    assert!(server.contains("hook-page"), "{server}");
}

// Where the plugin host runs Start's own splitter (the config sets
// `splitBehavior` or `compilerPlugins`: `routes_split_in_host`), oj's
// stands aside on both sides: the route keeps its component and its server
// handler, nothing is split, and the host's plugins do all of it after the
// compile (they count what the handler shares with the component before
// they delete it).
#[tokio::test(flavor = "multi_thread")]
async fn a_route_leaves_whole_where_its_host_splits_routes() {
    let app = route_with_a_server_handler();
    for target in [CodeTarget::Client, CodeTarget::Server] {
        let outputs = bundle_output(
            &app,
            "src/entry.ts",
            vec![Pluginable::new_shared(
                StartCodePlugin::new(&app.dir, target.clone()).routes_split_in_host(true),
            )],
        )
        .await
        .unwrap();
        let chunks: Vec<(String, String)> = outputs
            .iter()
            .filter_map(|o| match o {
                rolldown_common::Output::Chunk(c) => Some((c.filename.to_string(), c.code.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            chunks.len(),
            1,
            "{target:?}: a split chunk: {:?}",
            chunks.iter().map(|c| &c.0).collect::<Vec<_>>()
        );
        let entry = &chunks[0].1;
        assert!(
            entry.contains("server-handler-only") && entry.contains("hook-page"),
            "{target:?}: oj split or deleted what the host's splitter does:\n{entry}"
        );
        assert!(
            !entry.contains("tsr-split") && !entry.contains("lazyRouteComponent"),
            "{target:?}:\n{entry}"
        );
    }
}

// The configured groupings (`codeSplittingOptions.defaultBehavior`, as
// `StartConfig::split_groupings` reads them) are the splitter's: a loader
// grouped with the component leaves the route for the split module.
#[tokio::test(flavor = "multi_thread")]
async fn the_configured_groupings_split_the_loader_with_the_component() {
    use oj_compiler::route_split::SplitNode;
    let app = route_with_a_server_handler();
    let route = app.dir.join("src/routes/hook.ts");
    let code = std::fs::read_to_string(&route).unwrap();
    std::fs::write(
        &route,
        code.replace(
            "  component:",
            "  loader: () => \"hook-loader-data\",\n  component:",
        ),
    )
    .unwrap();
    let chunks_with = |groupings: Option<Vec<Vec<SplitNode>>>| {
        let app = &app;
        async move {
            let outputs = bundle_output(
                app,
                "src/entry.ts",
                vec![Pluginable::new_shared(
                    StartCodePlugin::new(&app.dir, CodeTarget::Client).with_groupings(groupings),
                )],
            )
            .await
            .unwrap();
            outputs
                .iter()
                .filter_map(|o| match o {
                    rolldown_common::Output::Chunk(c) => {
                        Some((c.filename.to_string(), c.code.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<(String, String)>>()
        }
    };
    let entry_of = |chunks: &[(String, String)]| {
        chunks
            .iter()
            .find(|(name, _)| name.starts_with("entry"))
            .unwrap()
            .1
            .clone()
    };
    // The default: the loader stays with the route.
    let chunks = chunks_with(None).await;
    let entry = entry_of(&chunks);
    assert!(entry.contains("hook-loader-data"), "{entry}");
    assert!(!entry.contains("hook-page"), "{entry}");
    // Grouped with the component, it leaves for the split module.
    let chunks = chunks_with(Some(vec![vec![SplitNode::Component, SplitNode::Loader]])).await;
    let entry = entry_of(&chunks);
    assert!(!entry.contains("hook-loader-data"), "{entry}");
    assert!(entry.contains("lazyFn("), "{entry}");
    let split = chunks
        .iter()
        .find(|(name, _)| !name.starts_with("entry"))
        .map(|(_, code)| code.clone())
        .unwrap_or_default();
    assert!(
        split.contains("hook-loader-data") && split.contains("hook-page"),
        "{split}"
    );
}

/// A stand-in for oj's copy of plugin-react's refresh runtime: the exports
/// the preamble and the wrapper call.
const STUB_REFRESH_RUNTIME: &str = "\
export function injectIntoGlobalHook(g) { g.__oj_refresh_hooked = true; }
export function register(type, id) {}
export function createSignatureFunctionForTransform() { return (type) => type; }
export function registerExportsForReactRefresh(id, exports) {}
export function validateRefreshBoundaryAndEnqueueUpdate(id, prev, next) { return null; }
";

/// The refresh plugins as the dev bundle runs them, over `start`'s cache:
/// the transform's registrations are what the wrapper reads, so it runs
/// first (rolldown runs transform hooks in plugin order).
fn refresh_plugins(start: &StartConfig) -> Vec<SharedPluginable> {
    vec![
        Pluginable::new_shared(super::refresh::RefreshPreamble {
            runtime: start.cache.join("react-refresh-runtime.js"),
            entry: start.cache.join("client-entry.tsx"),
        }),
        Pluginable::new_shared(super::refresh::RefreshTransform {
            jsx: oj_compiler::JsxConfig::default(),
        }),
        Pluginable::new_shared(super::refresh::RefreshWrapper::new("react")),
    ]
}

/// The chunks of `out`: file name, code, whether it is an entry.
fn chunks(out: &[rolldown_common::Output]) -> Vec<(&str, &str, bool)> {
    out.iter()
        .filter_map(|o| match o {
            rolldown_common::Output::Chunk(c) => {
                Some((c.filename.as_str(), c.code.as_str(), c.is_entry))
            }
            _ => None,
        })
        .collect()
}

// The shape that broke every fresh page load of a code-split app: a component
// the entry renders and a lazy route also imports lands in a shared chunk the
// entry chunk imports, so the chunk's wrapper check (`$RefreshReg$` set?) runs
// before the entry chunk's own body. The preamble is the runtime module's
// tail now, and every wrapped module imports the runtime, so ES module order
// evaluates it first in whatever chunk rolldown puts it.
#[tokio::test(flavor = "multi_thread")]
async fn the_refresh_preamble_evaluates_before_every_wrapped_module() {
    use rolldown_common::{
        CodeSplittingMode, ManualCodeSplittingOptions, MatchGroup, MatchGroupName, MatchGroupTest,
    };
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"refresh-order","private":true,"type":"module"}"#,
        ),
        (
            "node_modules/react/package.json",
            r#"{"name":"react","version":"19.2.0","main":"index.js"}"#,
        ),
        ("node_modules/react/index.js", "export const version = \"19.2.0\";\n"),
        (
            "node_modules/react/jsx-dev-runtime.js",
            "export function jsxDEV(type, props) { return { type, props }; }\nexport const Fragment = Symbol.for(\"fragment\");\n",
        ),
        (".oj-cache/v1/start/react-refresh-runtime.js", STUB_REFRESH_RUNTIME),
        (
            ".oj-cache/v1/start/client-entry.tsx",
            "import { Shell } from \"../../../src/shell\";\nimport(\"../../../src/routes/a\");\nimport(\"../../../src/routes/b\");\nconsole.log(<Shell />);\n",
        ),
        (
            "src/shell.tsx",
            "export function Shell() { return <div>shell</div>; }\n",
        ),
        (
            "src/routes/a.tsx",
            "import { Shell } from \"../shell\";\nexport function A() { return <Shell />; }\n",
        ),
        (
            "src/routes/b.tsx",
            "import { Shell } from \"../shell\";\nexport function B() { return <Shell />; }\n",
        ),
    ]);
    let start = app.start();
    // As the dev bundle: Vite's client build keeps no entry signature. The
    // app's chunk policy (a vendor group, here one for the shared component)
    // puts what the entry renders into a chunk the entry chunk imports, as
    // rolldown does on its own for a module the entry and lazy routes share.
    let shared = CodeSplittingMode::Advanced(ManualCodeSplittingOptions {
        groups: Some(vec![MatchGroup {
            name: MatchGroupName::Static("shared".into()),
            test: Some(MatchGroupTest::Regex(
                rolldown_utils::js_regex::HybridRegex::new("src/shell").unwrap(),
            )),
            ..Default::default()
        }]),
        ..Default::default()
    });
    let out = bundle_with(
        &app,
        ".oj-cache/v1/start/client-entry.tsx",
        refresh_plugins(&start),
        |options| {
            options.preserve_entry_signatures =
                Some(rolldown_common::PreserveEntrySignatures::False);
            options.code_splitting = Some(shared);
        },
    )
    .await
    .unwrap();
    let chunks = chunks(&out);
    // A wrapped module registers its components as it evaluates
    // (`$RefreshReg$(_c, "Shell")`, the refresh transform's calls the wrapper
    // keys on); its `$RefreshReg$` check sits right after them, inside an
    // `import.meta.hot` block this plain bundle (no dev engine) drops.
    let registration = regex::Regex::new(r"\$RefreshReg\$[\w$]*\(_c").unwrap();
    let first_registration = |code: &str| registration.find(code).map(|m| m.start());
    // The wrapper's own registration function, which calls the runtime.
    let wrapped = regex::Regex::new(r"function \$RefreshReg\$[\w$]*\(type, id\)").unwrap();
    const STUBS: &str = "window.$RefreshReg$ = () => {};";
    // The shape under test: the shared component is wrapped, outside the entry.
    let shared = chunks
        .iter()
        .find(|(_, code, _)| code.contains("\"Shell\")"))
        .expect("a chunk registers Shell");
    assert!(
        !shared.2,
        "Shell lands in a shared chunk, not the entry: {:?} of {:?}",
        shared.0,
        chunks.iter().map(|(n, _, e)| (*n, *e)).collect::<Vec<_>>()
    );
    assert!(
        wrapped.is_match(shared.1),
        "the shared chunk is wrapped:\n{}",
        shared.1
    );
    // The preamble runs once, where the runtime is.
    let with_stubs: Vec<_> = chunks
        .iter()
        .filter(|(_, code, _)| code.contains(STUBS))
        .collect();
    assert_eq!(
        with_stubs.len(),
        1,
        "one chunk installs the preamble: {with_stubs:?}"
    );
    let (runtime_chunk, runtime_code, _) = with_stubs[0];
    assert!(
        runtime_code.contains("function injectIntoGlobalHook"),
        "the preamble is the runtime module's tail"
    );
    // Every chunk with a wrapped module evaluates the preamble first: in the
    // runtime's chunk it is rendered ahead of the first registration (the
    // runtime has the lowest execution order of the modules that import it);
    // elsewhere the chunk imports the runtime's chunk, which ES module order
    // evaluates before the importer's body.
    for (name, code, _) in &chunks {
        let Some(check) = first_registration(code) else {
            continue;
        };
        assert!(
            wrapped.is_match(code),
            "{name}: a module that registers components is wrapped:\n{code}"
        );
        if *name == *runtime_chunk {
            let stubs = code.find(STUBS).unwrap();
            assert!(
                stubs < check,
                "{name}: the preamble precedes the first wrapped module"
            );
        } else {
            let imports_runtime = format!("\"./{runtime_chunk}\"");
            assert!(
                code.contains(&imports_runtime),
                "{name} imports the runtime's chunk {runtime_chunk}:\n{code}"
            );
        }
    }
    // The entry reaches the runtime through its first import (ahead of
    // react-dom's module body), so its chunk evaluates the runtime's.
    let (entry_name, entry_code, _) = chunks.iter().find(|(_, _, is_entry)| *is_entry).unwrap();
    assert!(
        *entry_name == *runtime_chunk || entry_code.contains(&format!("\"./{runtime_chunk}\"")),
        "{entry_name} evaluates the runtime chunk {runtime_chunk}:\n{entry_code}"
    );
}

// A `define` of `import.meta.env.X` (the config's, an environment's, a
// plugin's) is in the `import.meta.env` object of the bundle it applies to,
// as Vite's define plugin folds the user's env defines into the object per
// environment; the SSR object keeps `SSR: true` and the client's never takes
// the ssr environment's key.
#[test]
fn a_defined_env_key_joins_the_bundles_import_meta_env_object() {
    let app = App::new(&[("package.json", r#"{"name":"define-env"}"#)]);
    let mut start = app.start();
    start.config = serde_json::from_value(serde_json::json!({
        "define": { "import.meta.env.VITE_API_URL": "\"https://api.example\"" },
        "environments": { "ssr": { "define": { "import.meta.env.VITE_SIDE": "\"server\"" } } }
    }))
    .unwrap();
    let object = |defines: &[(String, String)]| {
        defines
            .iter()
            .find(|(k, _)| k == "import.meta.env")
            .map(|(_, v)| v.clone())
            .expect("an import.meta.env define")
    };
    let plugin = [(
        "import.meta.env.VITE_PLUGIN".to_string(),
        "\"plugin\"".to_string(),
    )];

    let client = object(&start.client_defines(&[], &plugin));
    for key in [
        r#""VITE_API_URL":"https://api.example""#,
        r#""VITE_PLUGIN":"plugin""#,
        r#""SSR":false"#,
    ] {
        assert!(
            client.contains(key),
            "{key} missing from the client object:\n{client}"
        );
    }
    assert!(
        !client.contains("VITE_SIDE"),
        "the ssr environment's define reached the client object:\n{client}"
    );

    let server = object(&start.server_defines("ssr", &[], &[]));
    for key in [
        r#""VITE_API_URL":"https://api.example""#,
        r#""VITE_SIDE":"server""#,
        r#""SSR":true"#,
    ] {
        assert!(
            server.contains(key),
            "{key} missing from the server object:\n{server}"
        );
    }
}

/// A chunk's sheet is named as Vite's css-post names the asset it emits.
#[test]
fn a_chunk_sheet_takes_the_chunks_name_with_css_for_its_extension() {
    use super::assets::chunk_sheet_stem;
    assert_eq!(chunk_sheet_stem("index", true, false), "index");
    assert_eq!(chunk_sheet_stem("dir/index", true, false), "index");
    assert_eq!(chunk_sheet_stem("routeTree.gen", false, false), "routeTree");
    assert_eq!(
        chunk_sheet_stem("use-cases.websites", false, false),
        "use-cases"
    );
    assert_eq!(
        chunk_sheet_stem("i18n-fn/marketing.home", false, false),
        "i18n-fn/marketing"
    );
    assert_eq!(
        chunk_sheet_stem("about-widget", false, false),
        "about-widget"
    );
    assert_eq!(chunk_sheet_stem(".hidden", false, false), ".hidden");
    // A pure CSS entry chunk (its facade a stylesheet) keeps the full name.
    assert_eq!(chunk_sheet_stem("styles/app", true, true), "styles/app");
}

/// A build under `.env` `NODE_ENV=development` is a development build, as
/// Vite's: the client resolves the `development` condition and
/// `process.env.NODE_ENV` is `"development"` whatever Start's config hook
/// defined (the plugin host resolves the config under production), while a
/// production build keeps the plugin's value.
#[test]
fn a_development_node_env_from_the_env_file_flavors_conditions_and_defines() {
    let app = App::new(&[(".env", "NODE_ENV=development\n")]);
    let mut start = app.start();
    start.command = super::Command::Build;
    start.mode = "production".into();
    start.app_env = oj_env::AppEnv::resolve(
        &oj_env::Env::from_vars::<&str, &str>([]),
        &app.dir,
        "production",
        vec!["VITE_".into()],
        "production",
    );
    assert!(!start.is_production());
    let conditions = start.client_conditions();
    assert!(
        conditions.iter().any(|c| c == "development")
            && !conditions.iter().any(|c| c == "production"),
        "{conditions:?}"
    );
    let plugin = [(
        "process.env.NODE_ENV".to_string(),
        "\"production\"".to_string(),
    )];
    let value = |defines: &[(String, String)], key: &str| {
        defines
            .iter()
            .rfind(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let client = start.client_defines(&[], &plugin);
    for key in [
        "process.env.NODE_ENV",
        "global.process.env.NODE_ENV",
        "globalThis.process.env.NODE_ENV",
    ] {
        assert_eq!(
            value(&client, key).as_deref(),
            Some("\"development\""),
            "{key} in the client defines"
        );
    }
    let server = start.server_defines("ssr", &[], &plugin);
    assert_eq!(
        value(&server, "process.env.NODE_ENV").as_deref(),
        Some("\"development\"")
    );

    // A production build: the condition and the define are production's.
    std::fs::remove_file(app.dir.join(".env")).unwrap();
    start.app_env = oj_env::AppEnv::resolve(
        &oj_env::Env::from_vars::<&str, &str>([]),
        &app.dir,
        "production",
        vec!["VITE_".into()],
        "production",
    );
    assert!(start.client_conditions().iter().any(|c| c == "production"));
    assert_eq!(
        value(&start.client_defines(&[], &plugin), "process.env.NODE_ENV").as_deref(),
        Some("\"production\"")
    );
}

/// Without an app `src/start.*`, a build enters `#tanstack-start-entry` at
/// the framework's default entry the extracted alias names, even under
/// node_modules (Vite bundles that file: the chunk is `start-<hash>.js`,
/// keyed by the file); the dev bundle keeps oj's stub of it.
#[test]
fn a_build_without_a_start_entry_takes_the_frameworks_default_file() {
    let app = App::new(&[(
        "node_modules/@tanstack/react-start/dist/plugin/default-entry/start.ts",
        "export const startInstance = undefined\n",
    )]);
    let default_entry = app
        .dir
        .join("node_modules/@tanstack/react-start/dist/plugin/default-entry/start.ts");
    let mut start = app.start();
    start.config = serde_json::from_value(serde_json::json!({
        "resolve": { "alias": [
            { "find": "#tanstack-start-entry", "replacement": default_entry.display().to_string() },
        ] }
    }))
    .unwrap();
    assert_eq!(
        start.start_entry(),
        start.cache.join("start-entry.ts"),
        "the dev bundle keeps the stub"
    );
    start.command = super::Command::Build;
    assert_eq!(start.start_entry(), default_entry, "a build takes the file");
    // The app's own entry wins in both.
    std::fs::create_dir_all(app.dir.join("src")).unwrap();
    std::fs::write(
        app.dir.join("src/start.ts"),
        "export const startInstance = 1\n",
    )
    .unwrap();
    assert_eq!(start.start_entry(), app.dir.join("src/start.ts"));
}

/// The environment build settings a Start build reads off the config:
/// `environments.<env>.build.minify` and `.sourcemap` before the top level's.
#[test]
fn environment_build_settings_come_before_the_top_levels() {
    use super::{environment_minify_setting, environment_sourcemap_setting};
    let cfg =
        |json: serde_json::Value| -> oj_config::OjConfig { serde_json::from_value(json).unwrap() };
    let c = cfg(serde_json::json!({
        "build": { "minify": "esbuild", "sourcemap": "hidden" },
        "environments": { "client": { "build": { "minify": false, "sourcemap": true } } }
    }));
    assert_eq!(
        environment_minify_setting(&c, "client"),
        Some((false, oj_config::Minifier::Off))
    );
    assert_eq!(
        environment_minify_setting(&c, "ssr"),
        Some((true, oj_config::Minifier::Esbuild)),
        "the top level reaches an environment without its own"
    );
    assert_eq!(
        environment_sourcemap_setting(&c, "client"),
        Some(oj_config::Sourcemap::File)
    );
    assert_eq!(
        environment_sourcemap_setting(&c, "ssr"),
        Some(oj_config::Sourcemap::Hidden)
    );
    let none = cfg(
        serde_json::json!({ "environments": { "ssr": { "build": { "sourcemap": "inline" } } } }),
    );
    assert_eq!(environment_minify_setting(&none, "client"), None);
    assert_eq!(environment_sourcemap_setting(&none, "client"), None);
    assert_eq!(
        environment_sourcemap_setting(&none, "ssr"),
        Some(oj_config::Sourcemap::Inline)
    );
    // The client's sheets follow the client environment's own minify.
    let app = App::new(&[]);
    let mut start = app.start();
    start.config = c;
    assert!(!Styles::new(&start).minify_client_for_tests());
    start.config = cfg(serde_json::json!({ "build": { "minify": false, "cssMinify": true } }));
    assert!(Styles::new(&start).minify_client_for_tests());
}

/// `new URL(file, import.meta.url)` in a build: an emitted file's URL keeps
/// the whole postfix (`?x=1`, `#frag`), an inlined data URL none, and a
/// file that is not there (a `/` public URL too) is rewritten to Vite's
/// `new URL("<url>", '' + import.meta.url)` with the URL as written.
#[tokio::test(flavor = "multi_thread")]
async fn import_meta_url_assets_keep_their_postfix_and_a_missing_file_is_rewritten() {
    let big = "b".repeat(5000);
    let app = App::new(&[
        (
            "src/entry.js",
            r#"export const a = new URL("./big.txt?x=1", import.meta.url);
export const b = new URL("./big.txt#frag", import.meta.url);
export const c = new URL("./tiny.txt?q=1#h", import.meta.url);
export const d = new URL("./missing.txt?v=1#h", import.meta.url);
export const e = new URL("/missing-public.png", import.meta.url);
"#,
        ),
        ("src/big.txt", big.as_str()),
        ("src/tiny.txt", "tiny"),
    ]);
    let start = app.start();
    let styles = Arc::new(Styles::new(&start));
    let emitter = Arc::new(Emitter::new(
        &app.dir.join("dist/client"),
        "/",
        Arc::clone(&styles),
    ));
    let code = bundle(
        &app,
        "src/entry.js",
        vec![
            Pluginable::new_shared(
                StartCodePlugin::new(&app.dir, CodeTarget::Client)
                    .with_built_urls(Arc::clone(&emitter), Vec::new()),
            ),
            Pluginable::new_shared(StartAssetsPlugin::new(
                &app.dir,
                styles,
                AssetMode::Build {
                    emitter: Arc::clone(&emitter),
                    server: false,
                    worker_chain: Vec::new(),
                },
            )),
        ],
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.message));
    let urls: Vec<&str> = code
        .lines()
        .filter_map(|l| l.split("new URL(").nth(1))
        .map(|rest| {
            rest.split(", \"\" + import.meta.url)")
                .next()
                .unwrap_or(rest)
        })
        .collect();
    assert_eq!(urls.len(), 5, "{code}");
    assert!(
        urls[0].starts_with("\"/assets/big-") && urls[0].ends_with(".txt?x=1\""),
        "{}",
        urls[0]
    );
    assert!(
        urls[1].starts_with("\"/assets/big-") && urls[1].ends_with(".txt#frag\""),
        "{}",
        urls[1]
    );
    assert!(
        urls[2].starts_with("\"data:text/plain;base64,")
            && !urls[2].contains('?')
            && !urls[2].contains('#'),
        "an inlined data URL carries no postfix: {}",
        urls[2]
    );
    assert_eq!(urls[3], "\"./missing.txt?v=1#h\"");
    assert_eq!(urls[4], "\"/missing-public.png\"");
}

/// A server function in a `.mts` module is split as one in a `.ts` module
/// (Start's TRANSFORM_ID_REGEX takes `.[cm]?[tj]sx?`): the server's caller
/// reaches it through `createSsrRpc`.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_function_in_an_mts_module_is_split() {
    let app = App::new(&[
        (
            "src/entry.ts",
            "import { fn } from \"./fns.mts\";\nconsole.log(fn);\n",
        ),
        (
            "src/fns.mts",
            "import { createServerFn } from \"@tanstack/react-start\";\nexport const fn = createServerFn().handler(async () => \"mts-handler-body\");\n",
        ),
        (
            "node_modules/@tanstack/react-start/package.json",
            r#"{"name":"@tanstack/react-start","exports":{".":"./index.js","./ssr-rpc":"./ssr-rpc.js"}}"#,
        ),
        (
            "node_modules/@tanstack/react-start/index.js",
            "export const createServerFn = () => ({ handler: (fn) => fn });",
        ),
        (
            "node_modules/@tanstack/react-start/ssr-rpc.js",
            "export const createSsrRpc = (id) => ({ rpc: id });",
        ),
    ]);
    let code = bundle(
        &app,
        "src/entry.ts",
        vec![Pluginable::new_shared(StartCodePlugin::new(
            &app.dir,
            CodeTarget::Server,
        ))],
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.message));
    let id = oj_compiler::server_fns::server_fn_id("src/fns.mts", "fn");
    assert!(code.contains(&id), "the ssr caller names the id:\n{code}");
    assert!(
        !code.contains("mts-handler-body"),
        "the handler left the caller for the provider:\n{code}"
    );
}

/// A module outside the root is named as Start's compiler names it,
/// `path.relative(root, file)` (`../shared/fns.ts`), which feeds the
/// function's id and its meta `filename`; oj named it by its absolute path.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_function_outside_the_root_takes_the_relative_path_in_its_id() {
    let app = App::new(&[
        (
            "app/entry.ts",
            "import { fn } from \"../shared/fns\";\nconsole.log(fn);\n",
        ),
        (
            "shared/fns.ts",
            "import { createServerFn } from \"@tanstack/react-start\";\nexport const fn = createServerFn().handler(async () => 1);\n",
        ),
        (
            "node_modules/@tanstack/react-start/package.json",
            r#"{"name":"@tanstack/react-start","exports":{".":"./index.js","./client-rpc":"./client-rpc.js"}}"#,
        ),
        (
            "node_modules/@tanstack/react-start/index.js",
            "export const createServerFn = () => ({ handler: (fn) => fn });",
        ),
        (
            "node_modules/@tanstack/react-start/client-rpc.js",
            "export const createClientRpc = (id) => ({ rpc: id });",
        ),
    ]);
    let root = app.dir.join("app");
    let code = bundle(
        &app,
        "app/entry.ts",
        vec![Pluginable::new_shared(StartCodePlugin::new(
            &root,
            CodeTarget::Client,
        ))],
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.message));
    let id = oj_compiler::server_fns::server_fn_id("../shared/fns.ts", "fn");
    assert!(
        code.contains(&id),
        "the id hashes ../shared/fns.ts:\n{code}"
    );
}

/// The start-app fixture's `node_modules` (its Vite, with the `postcss` the
/// PostCSS engine runs); None, after saying why, without it.
fn fixture_modules() -> Option<PathBuf> {
    let modules = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-app/node_modules")
        .canonicalize()
        .ok()
        .filter(|m| m.join("vite").is_dir());
    if modules.is_none() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-app fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-app");
    }
    modules
}

/// Start dev's `?inline` sheet goes through the app's PostCSS config, as
/// Vite's dev compiles it (vite:css transforms `?inline`: `inline` is no
/// special query), with the sheet's plain `@import`s inlined ahead of the
/// config's plugins, as postcss-import runs. The dev path gated the engine
/// on Tailwind's directives alone, so a plugin of the app's own missed the
/// sheet and its `@import` stayed in the rendered `<style>`.
#[tokio::test]
async fn a_dev_inline_sheet_runs_the_apps_postcss_config_over_its_inlined_imports() {
    let Some(modules) = fixture_modules() else {
        return;
    };
    let app = App::new(&[
        ("package.json", r#"{"name":"inline-postcss","type":"module"}"#),
        (
            "postcss.config.js",
            "export default { plugins: [{ postcssPlugin: \"mark\", Once(root) { \
             root.walkRules((rule) => { rule.append({ prop: \"--postcss\", value: \"ran\" }); }); } }] };\n",
        ),
        ("src/base.css", ".base {\n  color: red;\n}\n"),
        ("src/inline.css", "@import \"./base.css\";\n\n.inline {\n  color: blue;\n}\n"),
    ]);
    std::os::unix::fs::symlink(modules, app.dir.join("node_modules")).unwrap();
    let styles = Styles::new(&app.start());
    let module = styles
        .dev_inline(&app.dir.join("src/inline.css"), None)
        .await
        .unwrap();
    assert!(module.starts_with("export default \""), "{module}");
    assert!(
        !module.contains("@import"),
        "the import was not inlined:\n{module}"
    );
    let base = module.find(".base").expect("the imported sheet's rule");
    let inline = module.find(".inline").expect("the sheet's own rule");
    assert!(
        base < inline,
        "the import is inlined in place, first:\n{module}"
    );
    assert_eq!(
        module.matches("--postcss").count(),
        2,
        "the config's plugin marks both rules:\n{module}"
    );
}

// The client bundle's import protection stamps a marker with the file's text
// as loaded, not as the pre-group transforms (the source tags, StyleX) hand
// it on: a change notification compares the stamp with the file's bytes, so
// a stamp of the tagged code would miss on every notification, and the
// other side's notification for an edit the client already re-read would
// drop the marker again (the race `oj_server::import_protection` keeps the
// stamp for).
#[tokio::test(flavor = "multi_thread")]
async fn a_tagged_modules_marker_is_stamped_with_the_files_text() {
    use oj_server::import_protection::{After, ImportProtection, Side};
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"tagged-marker","private":true,"type":"module"}"#,
        ),
        (
            "node_modules/react/package.json",
            r#"{"name":"react","version":"19.2.0","main":"index.js"}"#,
        ),
        ("node_modules/react/index.js", "export const version = \"19.2.0\";\n"),
        (
            "node_modules/react/jsx-runtime.js",
            "export function jsx(type, props) { return { type, props }; }\nexport const jsxs = jsx;\nexport const Fragment = Symbol.for(\"fragment\");\n",
        ),
        (
            "node_modules/react/jsx-dev-runtime.js",
            "export function jsxDEV(type, props) { return { type, props }; }\nexport const Fragment = Symbol.for(\"fragment\");\n",
        ),
        (
            "src/entry.tsx",
            "import { Db } from \"./db\";\nexport const App = () => <p><Db /></p>;\n",
        ),
        (
            "src/db.tsx",
            "import \"@tanstack/react-start/server-only\";\nexport const Db = () => <p>db</p>;\n",
        ),
    ]);
    let options = serde_json::json!({
        "version": "1.171.49",
        "srcDirectory": "src",
        "enabled": true,
        "devBehavior": "mock",
        "mockAccess": "error",
        "onViolation": false,
        "include": [],
        "exclude": [],
        "ignoreImporters": [],
        "client": { "specifiers": null, "files": null, "excludeFiles": null },
        "server": { "specifiers": null, "files": null, "excludeFiles": null },
        "maxTraceDepth": null,
    });
    let ip = ImportProtection::native(&app.dir, Some(&options)).expect("native import protection");
    let plugins: Vec<SharedPluginable> = vec![
        Pluginable::new_shared(super::refresh::SourceTagsPre {
            tags: Arc::new(oj_compiler::source_tags::SourceTags::new(&app.dir)),
        }),
        Pluginable::new_shared(super::import_protection::ImportProtectionPlugin(
            Arc::clone(&ip),
        )),
    ];
    let code = bundle(&app, "src/entry.tsx", plugins).await.unwrap();
    assert!(
        code.contains("data-tsd-source"),
        "the entry was not tagged:\n{code}"
    );
    // The marked module is its mock in the client bundle (its marker read
    // where its text is), the entry's tags the source tags plugin's.
    assert!(
        !code.contains("<p>db</p>") && !code.contains("\"db\""),
        "the marked module's own code was bundled:\n{code}"
    );
    let entry = app.dir.join("src/entry.tsx").to_string_lossy().into_owned();
    let db = app.dir.join("src/db.tsx").to_string_lossy().into_owned();
    // The server's notification for a file whose text is as the client
    // read it: the marker stays.
    ip.changed(Side::Server, &db);
    let answer = ip
        .after_resolve(Side::Client, &entry, "./db", Some(&db))
        .unwrap();
    assert!(
        matches!(answer, After::Mocked(_)),
        "the marker was dropped: the stamp was not of the file's text"
    );
}

/// Under `"mock"`, a denied barrel whose names come through `export *`
/// alone: the importer links on the mock, as it does with Start's plugin,
/// which rewrites the importer's names into reads off the denied file's
/// mock. The self-denial module of the file itself names none of them.
#[tokio::test(flavor = "multi_thread")]
async fn under_mock_an_importer_of_a_denied_export_star_barrel_links_on_the_mock() {
    use oj_server::import_protection::ImportProtection;
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"denied-barrel","private":true,"type":"module"}"#,
        ),
        (
            "src/entry.ts",
            "import { db } from \"./api.server\";\nconsole.log(db);\n",
        ),
        ("src/api.server.ts", "export * from \"./api-impl\";\n"),
        (
            "src/api-impl.ts",
            "export const db = { name: \"real-db\" };\n",
        ),
    ]);
    let options = serde_json::json!({
        "version": "1.171.49",
        "srcDirectory": "src",
        "enabled": true,
        "devBehavior": "mock",
        "mockAccess": "error",
        "onViolation": false,
        "include": [],
        "exclude": [],
        "ignoreImporters": [],
        "client": { "specifiers": null, "files": null, "excludeFiles": null },
        "server": { "specifiers": null, "files": null, "excludeFiles": null },
        "maxTraceDepth": null,
    });
    let ip = ImportProtection::native(&app.dir, Some(&options)).expect("native import protection");
    let plugins: Vec<SharedPluginable> = vec![Pluginable::new_shared(
        super::import_protection::ImportProtectionPlugin(Arc::clone(&ip)),
    )];
    let code = bundle(&app, "src/entry.ts", plugins)
        .await
        .unwrap_or_else(|err| panic!("the importer did not link on the mock: {err}"));
    // `const db = mock.db;` of the edge, with the mock's default inlined by
    // the bundler (`(__createMock("mock")).db`).
    assert!(
        code.lines()
            .any(|line| line.starts_with("const db = ") && line.ends_with(".db;")),
        "the name is not read off the mock:\n{code}"
    );
    assert!(
        !code.contains("real-db"),
        "the denied file's own code was bundled:\n{code}"
    );
}

/// Start's defaults under `"mock"` for the bundle tests below.
fn mock_options() -> serde_json::Value {
    serde_json::json!({
        "version": "1.171.49",
        "srcDirectory": "src",
        "enabled": true,
        "devBehavior": "mock",
        "mockAccess": "error",
        "onViolation": false,
        "include": [],
        "exclude": [],
        "ignoreImporters": [],
        "client": { "specifiers": null, "files": null, "excludeFiles": null },
        "server": { "specifiers": null, "files": null, "excludeFiles": null },
        "maxTraceDepth": null,
    })
}

fn mock_plugins(app: &App) -> Vec<SharedPluginable> {
    use oj_server::import_protection::ImportProtection;
    let ip = ImportProtection::native(&app.dir, Some(&mock_options()))
        .expect("native import protection");
    vec![Pluginable::new_shared(
        super::import_protection::ImportProtectionPlugin(ip),
    )]
}

/// Under `"mock"`, a denied file two chunks import: the mock runtime both
/// take their mock from is hoisted into a chunk of its own, which rolldown
/// names after the runtime's id (its payload in base64, hundreds of
/// characters). The dev bundle's `chunkFileNames` gives it a name the file
/// system takes, and the bundle writes.
#[tokio::test(flavor = "multi_thread")]
async fn under_mock_a_runtime_two_chunks_share_is_written_under_a_short_name() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"two-chunks","private":true,"type":"module"}"#,
        ),
        (
            "src/entry.ts",
            "export const pages = [() => import(\"./a\"), () => import(\"./b\")];\n",
        ),
        (
            "src/a.ts",
            "import { db } from \"./db.server\";\nexport const a = db.name;\n",
        ),
        (
            "src/b.ts",
            "import { db, query } from \"./db.server\";\nexport const b = db.name + query();\n",
        ),
        (
            "src/db.server.ts",
            "export const db = { name: \"db-server-file\" };\nexport function query() {\n  return \"q\";\n}\n",
        ),
    ]);
    let out = app.dir.join("out");
    let options = BundlerOptions {
        input: Some(vec![InputItem {
            name: Some("entry".into()),
            import: app.dir.join("src/entry.ts").to_string_lossy().into_owned(),
        }]),
        cwd: Some(app.dir.clone()),
        dir: Some(out.to_string_lossy().into_owned()),
        platform: Some(Platform::Browser),
        format: Some(OutputFormat::Esm),
        chunk_filenames: Some(super::import_protection::chunk_file_names()),
        ..Default::default()
    };
    let mut bundler = BundlerBuilder::default()
        .with_plugins(mock_plugins(&app))
        .with_options(options)
        .build()
        .unwrap();
    let written = bundler
        .write()
        .await
        .unwrap_or_else(|errs| panic!("the bundle did not write: {errs:?}"));
    let _ = bundler.close().await;
    let chunks: Vec<&rolldown_common::OutputChunk> = written
        .assets
        .iter()
        .filter_map(|o| match o {
            rolldown_common::Output::Chunk(c) => Some(c.as_ref()),
            _ => None,
        })
        .collect();
    for chunk in &chunks {
        assert!(
            chunk.filename.len() < 255,
            "a chunk name past the file system's limit: {}",
            chunk.filename
        );
        assert!(
            out.join(chunk.filename.as_str()).is_file(),
            "{} was not written",
            chunk.filename
        );
    }
    let runtime = chunks
        .iter()
        .find(|c| c.code.contains("function __createMock(name)"))
        .expect("the mock runtime is in the bundle");
    assert!(
        runtime.filename.starts_with("import-protection-") && runtime.filename.ends_with(".js"),
        "the runtime's chunk is named {}",
        runtime.filename
    );
    // The route chunks keep rolldown's own names.
    let routes: Vec<&&rolldown_common::OutputChunk> = chunks
        .iter()
        .filter(|c| c.filename.starts_with("a-") || c.filename.starts_with("b-"))
        .collect();
    assert_eq!(
        routes.len(),
        2,
        "{:?}",
        chunks.iter().map(|c| &c.filename).collect::<Vec<_>>()
    );
    for route in routes {
        assert!(
            route.imports.iter().any(|i| i == &runtime.filename),
            "{} does not import the runtime chunk {}: {:?}",
            route.filename,
            runtime.filename,
            route.imports
        );
        assert!(!route.code.contains("db-server-file"), "{}", route.code);
    }
}

/// Under `"mock"`, a module marked server-only by its own marker import is
/// its mock in the first bundle that reads it, though its importer was
/// bound to the file ahead of the marker: the real export never reaches
/// the client.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_only_marked_module_is_its_mock_in_the_first_bundle() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"marked","private":true,"type":"module"}"#,
        ),
        (
            "src/entry.ts",
            "import { marked } from \"./marked-server\";\nconsole.log(marked);\n",
        ),
        (
            "src/marked-server.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const marked = \"marked-server-value\";\n",
        ),
    ]);
    let code = bundle(&app, "src/entry.ts", mock_plugins(&app))
        .await
        .unwrap_or_else(|err| panic!("the bundle failed: {err}"));
    assert!(
        !code.contains("marked-server-value"),
        "the marked module's own code reached the client bundle:\n{code}"
    );
    assert!(
        code.lines()
            .any(|line| line.starts_with("const marked = ") && line.ends_with(".marked;")),
        "the name is not read off the mock:\n{code}"
    );
    assert!(
        code.contains("function __createMock(name)"),
        "the mock runtime is not in the bundle:\n{code}"
    );
}

/// Under `"mock"`, a barrel that `export *`s a denied file: the edge the
/// barrel gets carries the file's own names, so the route that imports one
/// of them through the barrel links on the mock, where an edge of no names
/// fails the whole bundle (`MISSING_EXPORT`).
#[tokio::test(flavor = "multi_thread")]
async fn under_mock_a_barrels_export_star_of_a_denied_file_links_on_the_files_names() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"barrel","private":true,"type":"module"}"#,
        ),
        (
            "src/entry.ts",
            "import { db } from \"./db-barrel\";\nconsole.log(db.name);\n",
        ),
        ("src/db-barrel.ts", "export * from \"./db.server\";\n"),
        (
            "src/db.server.ts",
            "export const db = { name: \"real-db\" };\n",
        ),
    ]);
    let code = bundle(&app, "src/entry.ts", mock_plugins(&app))
        .await
        .unwrap_or_else(|err| panic!("the barrel's importer did not link on the mock: {err}"));
    assert!(
        code.lines()
            .any(|line| line.starts_with("const db = ") && line.ends_with(".db;")),
        "the name is not read off the mock:\n{code}"
    );
    assert!(
        !code.contains("real-db"),
        "the denied file's own code was bundled:\n{code}"
    );
}
