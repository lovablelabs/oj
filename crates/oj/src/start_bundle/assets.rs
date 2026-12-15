// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Vite's asset, stylesheet and worker import conventions in a Start bundle
//! (vite:asset, vite:css, vite:worker): `?raw`, `?url`, `?inline`,
//! `?no-inline`, `?worker` / `?sharedworker` (with `&url` or `&inline`), bare
//! font/image/media imports and stylesheet imports. A module is classified by
//! its id at load, as Vite's load hooks key on it, so whichever plugin
//! answered the import the id says what it is.
//!
//! The dev bundle points at the files on the dev server (`/@oj-start/fs/...`,
//! the worker's own URL on the dev pipeline); a build emits them through one
//! content-hash [`Emitter`] shared by the client, server and worker bundles,
//! so a server render and the browser agree on every `/assets/<hash>` URL.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rolldown_common::ModuleType;
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, Plugin, PluginContext, SharedLoadPluginContext,
};

use super::StartConfig;

/// What an asset import is, from its query and extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssetTag {
    Raw,
    Url,
    Inline,
    Css,
    Worker {
        shared: bool,
        form: WorkerForm,
    },
    /// `.wasm?init`: Vite's wasm plugin's module, an `initWasm` over the
    /// file's URL.
    WasmInit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerForm {
    /// `?worker`: a constructor wrapper.
    Module,
    /// `?worker&url`: the worker's URL.
    Url,
    /// `?worker&inline` (bundled environments): the bundle inside the importer.
    Inline,
}

/// Whether `query` (`?a&b=c`) carries the flag `name`, Vite's
/// `(\?|&)name(?:&|$)` (an `=value` makes it another parameter).
fn has_flag(query: &str, name: &str) -> bool {
    query
        .trim_start_matches('?')
        .split('&')
        .any(|part| part == name)
}

/// Vite's noInlineRE (`[?&]no-inline\b`): also `?no-inline=...` and
/// `?no-inline-x`, as [`has_inline`] reads `inline`.
fn has_no_inline(query: &str) -> bool {
    oj_server::has_word_param(&format!("?{}", query.trim_start_matches('?')), "no-inline")
}

/// Vite's inlineRE (`[?&]inline\b`): also `?inline=...` and `?inline-x`.
fn has_inline(query: &str) -> bool {
    query.trim_start_matches('?').split('&').any(|part| {
        part.strip_prefix("inline").is_some_and(|rest| {
            !rest
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    })
}

/// A file type whose bare import is its URL: Vite's `KNOWN_ASSET_TYPES`
/// (oj_compiler's copy, images, media, fonts, pdf and txt among them), plus
/// `.wasm`, which oj has always served by URL. An `.svg` is left to the
/// plugins first (svgr's `?react`, a componentizing plugin) and falls back to
/// its URL in [`StartAssetsPlugin::module`]. A type outside the list that
/// rolldown read as JavaScript failed the bundle with "stream did not
/// contain valid UTF-8" on the first binary byte.
fn is_asset_ext(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("wasm")
        || (!ext.eq_ignore_ascii_case("svg") && oj_compiler::assets::is_asset_ext(ext))
}
/// Vite's CSS_LANGS_RE.
const STYLE_EXTS: &[&str] = &[
    "css", "less", "sass", "scss", "styl", "stylus", "pcss", "postcss", "sss",
];

fn ext_of(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
}

pub(crate) fn is_style_path(path: &str) -> bool {
    STYLE_EXTS.contains(&ext_of(path))
}

/// A CSS module (`x.module.css`, any compiled language).
pub(crate) fn is_css_module(path: &str) -> bool {
    let name = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    is_style_path(path) && name.ends_with(".module")
}

/// The asset an import (a specifier, or a resolved `/abs/x.png?url` id) is,
/// by its query and extension; `None` when it is no asset import. `dev`: the
/// unbundled dev pipeline ignores `&inline` on a worker, as Vite's does.
pub(crate) fn asset_tag(root: &Path, source: &str, dev: bool) -> Option<AssetTag> {
    if source.starts_with('\0') {
        return None;
    }
    let (path, query) = match source.find('?') {
        Some(i) => (&source[..i], &source[i..]),
        None => (source, ""),
    };
    let worker = has_flag(query, "worker");
    if worker || has_flag(query, "sharedworker") {
        // A bundled environment checks `&inline` before `&url`.
        let form = if !dev && has_inline(query) {
            WorkerForm::Inline
        } else if has_flag(query, "url") {
            WorkerForm::Url
        } else {
            WorkerForm::Module
        };
        return Some(AssetTag::Worker {
            shared: !worker,
            form,
        });
    }
    if has_flag(query, "raw") {
        return Some(AssetTag::Raw);
    }
    // Vite's wasm plugin (vite:wasm-helper) takes `.wasm?init` before the
    // asset plugin sees the file.
    if has_flag(query, "init") && ext_of(path).eq_ignore_ascii_case("wasm") {
        return Some(AssetTag::WasmInit);
    }
    // Vite's shouldInline: `no-inline` wins, then `inline` (even with `url`).
    if has_no_inline(query) {
        return Some(AssetTag::Url);
    }
    if has_inline(query) {
        return Some(AssetTag::Inline);
    }
    if has_flag(query, "url")
        || is_asset_ext(ext_of(path))
        || oj_compiler::assets::is_included_asset(root, path)
    {
        return Some(AssetTag::Url);
    }
    is_style_path(path).then_some(AssetTag::Css)
}

/// The lazily started CSS engines a bundle compiles stylesheets on.
#[derive(Default)]
pub(crate) struct StyleEngines {
    preprocess: tokio::sync::OnceCell<Arc<oj_server::css_engine::CssEngine>>,
    tailwind: tokio::sync::OnceCell<Arc<oj_server::css_engine::CssEngine>>,
}

impl StyleEngines {
    async fn preprocess(
        &self,
        root: &Path,
    ) -> Result<Arc<oj_server::css_engine::CssEngine>, String> {
        self.preprocess
            .get_or_try_init(|| oj_server::css_engine::CssEngine::preprocess(root, None))
            .await
            .cloned()
            .map_err(|e| e.to_string())
    }

    async fn tailwind(&self, root: &Path) -> Result<Arc<oj_server::css_engine::CssEngine>, String> {
        self.tailwind
            .get_or_try_init(|| oj_server::css_engine::CssEngine::tailwind(root, None))
            .await
            .cloned()
            .map_err(|e| e.to_string())
    }
}

/// A sheet the dev bundle ran through the plugins (see `Styles::dev_sheets`).
struct DevSheet {
    stamp: u64,
    /// For a sheet a plugin serves, a hash of what its `load` returned: the
    /// sheet is current while the plugin returns the same text, whatever the
    /// stamp (UnoCSS's grows as modules transform, with no file edit).
    loaded: Option<u64>,
    css: String,
}

fn text_hash(text: &str) -> u64 {
    source_hash(text.as_bytes())
}

/// The key an emitted file dedupes by (see `Emitter::by_source`).
fn source_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// The stylesheet pipeline the dev server's SSR renders from (preprocessor,
/// CSS-module scoping, lightningcss), so class names agree across the server
/// render, the client and the build.
pub(crate) struct Styles {
    root: PathBuf,
    css: Option<oj_config::CssConfig>,
    /// The client's numeric `build.assetsInlineLimit` (its environment's own
    /// first), for the urls a dev sheet names.
    inline_limit: u64,
    modules: oj_css::CssModulesOptions,
    engines: StyleEngines,
    /// `build.cssMinify` per environment and `build.cssTarget`, read at the
    /// top level: a Start build runs under Vite's builder with
    /// `builder.sharedPlugins`, whose core plugins are the ones the first
    /// config resolved (its `build` the top level's, every environment's
    /// own `cssMinify`/`cssTarget` aside), so css-post's finalizeCss
    /// minifies every environment's sheets by that; a plain `vite build`
    /// patches `config.build` with the built environment's own (build.ts
    /// `createBuilder`), which `crate::build` reads per environment.
    minify_client: bool,
    minify_ssr: bool,
    /// A development app (`oj dev`, or a build in a development mode): the
    /// Tailwind engine runs its PostCSS under `NODE_ENV=development`, as
    /// Vite's process does. The engine's `process.env` is the process's,
    /// so a production setting from here would reach the SSR engine too,
    /// and React's production jsx-dev-runtime has no `jsxDEV`.
    dev: bool,
    /// Whether the root has a PostCSS config: Vite runs it on every sheet,
    /// Tailwind's plugin and the app's own alike, so every sheet goes
    /// through the engine; without one, the Tailwind engine runs on the
    /// sheets that use Tailwind alone.
    postcss: bool,
    targets: Vec<String>,
    /// The dev urls' prefix under `base`.
    url_base: String,
    /// The sheets the dev client bundle ran through the plugins, after their
    /// "normal" transforms, stamped with the bundle that compiled them: a
    /// page's `<link>` serves one without running the plugins again until the
    /// next bundle or style edit, as Vite serves a sheet's import and its CSS
    /// from one transform.
    dev_sheets: Mutex<HashMap<PathBuf, DevSheet>>,
    dev_stamp: std::sync::atomic::AtomicU64,
}

impl Styles {
    /// The client's `build.assetsInlineLimit` (see [`client_inline_limit`]).
    pub(crate) fn inline_limit(&self) -> u64 {
        self.inline_limit
    }

    pub fn new(start: &StartConfig) -> Styles {
        /// The client environment's `build.cssMinify`, as Vite resolves it
        /// (build.ts: the user's `cssMinify`, else whether the environment's
        /// own `build.minify` is on, `environments.client.build.minify`
        /// before the top level's): `environments.client.build.minify:
        /// false` leaves the client's sheets unminified too.
        fn client_css_minify(config: &oj_config::OjConfig) -> bool {
            let css_minify_set = config
                .build
                .as_ref()
                .and_then(|b| b.css_minify.as_ref())
                .is_some();
            if css_minify_set {
                return oj_config::build_css_minify(config, false);
            }
            super::environment_minify_setting(config, "client")
                .map(|(on, _)| on)
                .unwrap_or_else(|| oj_config::build_css_minify(config, false))
        }
        Styles {
            root: start.root.clone(),
            css: start.config.css.clone(),
            inline_limit: client_inline_limit(&start.config),
            modules: oj_server::css_modules_options(&start.config),
            engines: StyleEngines::default(),
            minify_client: client_css_minify(&start.config),
            minify_ssr: oj_config::build_css_minify(&start.config, true),
            dev: !start.is_production(),
            postcss: oj_server::has_postcss_config(&start.root),
            targets: oj_config::build_css_targets(&start.config),
            url_base: start.dev_url_base(),
            dev_sheets: Mutex::new(HashMap::new()),
            dev_stamp: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The client's `cssMinify`, for the tests.
    #[cfg(test)]
    pub fn minify_client_for_tests(&self) -> bool {
        self.minify_client
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A dev bundle started, or a style input changed: every kept sheet may
    /// be stale.
    pub fn dev_sheets_stale(&self) {
        self.dev_stamp
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// The current stamp, read before a sheet's sources are, so an edit that
    /// lands mid-compile leaves what the compile keeps stale.
    pub(crate) fn dev_stamp(&self) -> u64 {
        self.dev_stamp.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `loaded`: what a plugin's `load` returned for a sheet with no file.
    pub(crate) fn keep_dev_sheet(
        &self,
        path: &Path,
        css: String,
        stamp: u64,
        loaded: Option<&str>,
    ) {
        let sheet = DevSheet {
            stamp,
            loaded: loaded.map(text_hash),
            css,
        };
        self.dev_sheets
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), sheet);
    }

    /// The sheet the current dev bundle compiled for the file at `path`, if
    /// it did.
    pub fn dev_sheet(&self, path: &Path) -> Option<String> {
        let stamp = self.dev_stamp.load(std::sync::atomic::Ordering::SeqCst);
        self.dev_sheets
            .lock()
            .unwrap()
            .get(path)
            .filter(|s| s.loaded.is_none() && s.stamp == stamp)
            .map(|s| s.css.clone())
    }

    /// The sheet the dev bundle compiled for a plugin-served `id`, if the
    /// plugin still loads the same text for it.
    pub fn dev_served_sheet(&self, id: &Path, loaded: &str) -> Option<String> {
        self.dev_sheets
            .lock()
            .unwrap()
            .get(id)
            .filter(|s| s.loaded == Some(text_hash(loaded)))
            .map(|s| s.css.clone())
    }

    fn inputs(&self) -> oj_server::StyleInputs<'_> {
        oj_server::StyleInputs {
            root: &self.root,
            css: self.css.as_ref(),
            resolve: oj_css::CssResolve {
                root: Some(&self.root),
                modules: &self.modules,
                ..oj_css::CssResolve::default()
            },
            inline: Box::new(|file, url| {
                Ok(oj_server::inline_url_under(file, url, self.inline_limit))
            }),
        }
    }

    /// A CSS module's or a preprocessor file's compile, from its source
    /// (after the "pre" plugin transforms): its JS (the class map) and its CSS.
    pub async fn compile(
        &self,
        path: &Path,
        source: String,
    ) -> Result<oj_server::StyleModule, String> {
        let engine = if oj_server::needs_preprocess_engine(path) {
            Some(self.engines.preprocess(&self.root).await?)
        } else {
            None
        };
        oj_server::compile_style_file(&self.inputs(), path, source, engine.as_deref()).await
    }

    /// A dev `?inline` sheet: the module the dev server renders for SSR,
    /// through the "pre" and "normal" slots of `slots`.
    pub async fn dev_inline(
        &self,
        path: &Path,
        slots: Option<oj_server::StyleSlots<'_>>,
    ) -> Result<String, String> {
        let source = oj_server::read_style_source(slots, path).await?;
        let engine = if oj_server::needs_preprocess_engine(path) {
            Some(self.engines.preprocess(&self.root).await?)
        } else {
            None
        };
        let root = self.root.clone();
        let engines = &self.engines;
        oj_server::start_dev_inline_style(
            &self.inputs(),
            path,
            source,
            engine.as_deref(),
            async || engines.tailwind(&root).await,
            self.postcss,
            &self.url_base,
            slots,
        )
        .await
    }

    /// A sheet through Vite's PostCSS chain: a plain sheet's `@import`s
    /// inlined first, as postcss-import runs ahead of everything else on a
    /// sheet that has one (an emitted sheet then carries no import that 404s
    /// from `assets/`, and Tailwind's plugin, which does not bail on an
    /// `@import`, sees none); then the app's PostCSS config when the root
    /// has one (Vite runs it on every sheet: a plugin of the app's own
    /// rewrites the plain sheets too), else Tailwind on a sheet that uses it
    /// (the substring rule the Start build always applied), else the sheet
    /// as is. A Tailwind sheet resolves its own imports in the engine.
    async fn tailwind(&self, path: &Path, css: String) -> Result<String, String> {
        let tailwind = needs_css_compile(&css);
        let css = if tailwind {
            css
        } else {
            oj_css::inline_imports_with(&css, path, &self.inputs().resolve)?.into_owned()
        };
        if !tailwind && !self.postcss {
            return Ok(css);
        }
        self.engines
            .tailwind(&self.root)
            .await?
            .compile_path(&css, path, serde_json::Value::Null, self.dev)
            .await
    }

    /// Vite's build minifyCSS (lightningcss for `build.cssTarget`).
    fn minify(&self, path: &Path, css: &str) -> Result<String, String> {
        let lightning = self
            .css
            .as_ref()
            .and_then(|c| c.lightningcss.as_ref())
            .map(oj_css::LightningOptions::from_json)
            .unwrap_or_default();
        oj_css::minify_css(&path.to_string_lossy(), css, &self.targets, &lightning)
    }
}

/// Whether a sheet needs Tailwind: any of its directives, as the server's
/// own gate decides (a second list here fell behind it, and a sheet with a
/// `@reference` alone was emitted as written).
pub(crate) fn needs_css_compile(src: &str) -> bool {
    oj_server::needs_css_compile(src)
}

/// A worker entry's bundle: the entry chunk's code and the file name the
/// bundler gave it (the chunks it loads are written already).
#[derive(Clone, Debug, Default)]
pub(crate) struct WorkerBundle {
    pub code: String,
    pub file_name: String,
    /// The entry chunk's name and source (Vite's chunk manifest of a worker
    /// bundle: `name`, `originalFileName`), for the manifest's
    /// `_worker_<file>` row.
    pub name: String,
    pub entry: PathBuf,
    /// The files the bundle's modules emitted (its chunk's
    /// `importedAssets`) and its stylesheets (`importedCss`): listed on the
    /// worker's manifest row, with no row of their own (Vite emits them with
    /// a `fileName` alone).
    pub assets: Vec<String>,
    pub css: Vec<String>,
    /// The bundle's other output files, written beside the entry: the
    /// chunks it loads, every chunk's map, the files rolldown emitted for
    /// it (Vite's `referencedAssets` of a worker bundle, less the module
    /// assets above).
    pub files: Vec<String>,
}

/// The first plugin of a client or server bundle: once the chunks are
/// rendered, its generateBundle drops the `?url` sheets no chunk's code
/// uses (see [`Emitter::prune_unused_url_sheets`]), ahead of the hooks that
/// read the bundle's assets (the host's generateBundle, the manifest). A
/// server bundle that emits assets first takes over the client's worker
/// bundles its modules reference (see [`Emitter::adopt_live_workers`]).
pub(crate) struct UrlSheetPruner {
    pub emitter: Arc<Emitter>,
    /// The client's emitter, for a server emitter of its own (a Worker
    /// environment with `build.emitAssets`): the worker bundles come from it.
    pub workers_from: Option<Arc<Emitter>>,
}

impl std::fmt::Debug for UrlSheetPruner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UrlSheetPruner")
    }
}

impl Plugin for UrlSheetPruner {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:start-url-sheets")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::GenerateBundle
    }

    async fn generate_bundle(
        &self,
        _ctx: &PluginContext,
        args: &mut rolldown_plugin::HookGenerateBundleArgs<'_>,
    ) -> rolldown_plugin::HookNoopReturn {
        if let Some(client) = &self.workers_from {
            let modules: Vec<&str> = args
                .bundle
                .iter()
                .filter_map(|o| match o {
                    rolldown_common::Output::Chunk(c) => {
                        Some(c.module_ids.iter().map(|id| id.as_ref()))
                    }
                    rolldown_common::Output::Asset(_) => None,
                })
                .flatten()
                .collect();
            self.emitter
                .adopt_live_workers(client, &modules)
                .map_err(|e| anyhow::anyhow!("the worker bundles of the server output: {e}"))?;
        }
        let workers = self.emitter.worker_bundle_codes();
        let codes: Vec<&str> = args
            .bundle
            .iter()
            .filter_map(|o| match o {
                rolldown_common::Output::Chunk(c) => Some(c.code.as_str()),
                rolldown_common::Output::Asset(_) => None,
            })
            .chain(workers.iter().map(String::as_str))
            .collect();
        self.emitter.prune_unused_url_sheets(&codes);
        Ok(())
    }
}

/// Bundles a worker entry on its own (Vite's bundleWorkerEntry), given the
/// entry and its bundle chain (the workers importing it, then the entry).
pub(crate) type WorkerBundler = Arc<
    dyn Fn(
            PathBuf,
            Vec<PathBuf>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<WorkerBundle, String>> + Send>,
        > + Send
        + Sync,
>;

/// Worker bundles in flight by entry and asking chain, each shared by the
/// loads that wait on it.
type WorkerBundling = HashMap<(PathBuf, Vec<PathBuf>), Arc<tokio::sync::OnceCell<WorkerBundle>>>;

/// The build's content-hash emitter: every asset, stylesheet and worker the
/// client, server and worker bundles import is written once into
/// `<client>/assets/<name>-<hash><ext>`, at the same URL for all of them.
/// A chunk's stylesheet as Vite's css-post emits it in renderChunk: the
/// chunk's CSS modules' sheets concatenated in module order, named after the
/// chunk and hashed by its content. `pure`: the chunk holds nothing but plain
/// CSS (no exports, no JS), so generateBundle drops it and the chunks that
/// imported it take its sheet, as Vite drops a pure CSS chunk.
struct ChunkSheet {
    /// The chunk's file name as renderChunk sees it (rolldown's preliminary
    /// name, a hash placeholder in it until the bundle is written).
    chunk: String,
    /// The sheet's file, relative to the client's output directory.
    file: String,
    url: String,
    modules: Vec<PathBuf>,
    pure: bool,
    /// Vite's `originalFileName` for the sheet's asset (css-post emits it
    /// under getChunkOriginalFileName: the chunk's facade relative to the
    /// root, NULs dropped), none for a chunk without a facade.
    origin: Option<String>,
}

/// `output.assetFileNames` for the sheets written here: a pattern, or the
/// app's function, called in the plugin host with the asset as Vite's
/// `PreRenderedAsset` describes it.
pub(crate) enum AssetNamer {
    Pattern(String),
    Host(Arc<oj_server::plugins::PluginHost>, u64),
}

/// Rolldown's sanitizeFileName for a `[name]`: the characters a file system
/// or a URL could take amiss become `_`; a `/` stays, so a chunk group's
/// `dir/name` keeps its directory.
pub(crate) fn sanitize_file_name(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '\u{0}'..='\u{1f}' | '\u{7f}' => '_',
            '"' | '#' | '$' | '%' | '&' | '*' | '+' | ',' | ':' | ';' | '<' | '=' | '>' | '?'
            | '[' | ']' | '^' | '`' | '{' | '|' | '}' => '_',
            c => c,
        })
        .collect()
}

/// The `[name]` of a chunk's stylesheet, as Vite's css-post names the asset:
/// an entry's (whose facade is not a stylesheet) is the chunk name's base
/// name with `.css` appended (`index`); any other chunk's is the chunk name
/// with its extension replaced by `.css` (`ensureFileExt`: `routeTree.gen`
/// becomes `routeTree`, `dir/name` keeps its directory).
pub(crate) fn chunk_sheet_stem(name: &str, is_entry: bool, facade_is_css: bool) -> String {
    if is_entry && !facade_is_css {
        return name.rsplit('/').next().unwrap_or(name).to_string();
    }
    let base_start = name.rfind('/').map_or(0, |i| i + 1);
    match name[base_start..].rfind('.') {
        // A leading dot is a hidden file's, not an extension's.
        Some(i) if i > 0 => name[..base_start + i].to_string(),
        _ => name.to_string(),
    }
}

pub(crate) struct Emitter {
    /// The environment's output directory, which the output-relative names
    /// (`<assetsDir>/x-HASH.css`) are written under.
    out_dir: PathBuf,
    /// `out_dir` under `assets_sub`: where the chunks' sheets and the
    /// emitted files go.
    assets_dir: PathBuf,
    /// `build.assetsDir` as an outDir-relative directory (`assets` by
    /// default, `static/js` nested, `` the output root): the leading
    /// segments of the emitted files' output-relative names.
    assets_sub: String,
    base: String,
    styles: Arc<Styles>,
    written: Mutex<std::collections::HashSet<String>>,
    /// Stylesheets mid-emit (a sheet's own `url()` naming itself must not recurse).
    emitting: Mutex<std::collections::HashSet<PathBuf>>,
    /// The client stylesheets the root route links, in link order.
    css_urls: Mutex<Vec<String>>,
    /// The finished sheet of each client CSS module (compiled, its `url()`s
    /// emitted, minified), waiting for the chunk that holds the module: as
    /// Vite's css-post keeps a module's CSS in `styles` until renderChunk
    /// emits the chunk's one sheet, so a sheet is named after its chunk.
    module_css: Mutex<HashMap<PathBuf, String>>,
    /// The chunks' stylesheets, as renderChunk wrote them, by the chunk's
    /// preliminary file name. The readers that list them sort what they take.
    chunk_sheets: Mutex<HashMap<String, ChunkSheet>>,
    /// The sheets a chunk took over from the pure CSS chunks it imported
    /// (generateBundle dropped them), by the chunk's preliminary file name.
    inherited: Mutex<HashMap<String, Vec<String>>>,
    /// The assets a chunk took over from the pure CSS chunks it imported
    /// (their sheets' `url()` files), by the chunk's preliminary file name:
    /// css-post's generateBundle adds a dropped chunk's `importedAssets` to
    /// each importer's with its `importedCss` (see `drop_pure_chunks`).
    inherited_assets: Mutex<HashMap<String, Vec<String>>>,
    /// The original file names generateBundle hooks gave an emitted asset
    /// by emitting its bytes again (rolldown dedupes the two into one asset
    /// under every name), by file: the manifest keeps a row under each.
    asset_origins: Mutex<HashMap<String, Vec<String>>>,
    /// The pure CSS chunks generateBundle dropped, by final file name, each
    /// with its sheets (its own and the ones it had taken over): a chunk
    /// that imported one with `import()` still names the file, and the
    /// preload helper answers for it as Vite's does (its sheets alone, the
    /// import itself replaced).
    removed_pure: Mutex<HashMap<String, Vec<String>>>,
    /// The sheets of the dropped pure CSS chunks that had no facade module:
    /// manifest rows keyed `_<file>`, as css-post's asset has no original
    /// file name for them.
    pure_unfacaded_sheets: Mutex<Vec<String>>,
    /// A plugin's CSS for a module no chunk holds (`plugin_css`), by module.
    standalone: Mutex<HashMap<PathBuf, String>>,
    /// `output.assetFileNames` for the sheets written here.
    asset_namer: Mutex<Option<AssetNamer>>,
    /// The environment's `build.cssMinify` (the client's, or ssr's for a
    /// server bundle that emits its assets).
    minify: bool,
    /// A server bundle's emitter (`build.emitAssets` on, as a Cloudflare
    /// Worker's is): its sheets and `url()` files go under its own output
    /// directory, as Vite's css-post and asset plugin write them there.
    server: bool,
    /// Every stylesheet emitted, linked or a `?url` asset, in emit order.
    emitted_css: Mutex<Vec<String>>,
    /// The assets written for a module (`?url` imports, workers, a sheet's
    /// `url()`s), by the importing module's id: Vite's
    /// `viteMetadata.importedAssets`, listed in the manifest's `assets`.
    module_assets: Mutex<HashMap<String, Vec<String>>>,
    /// Every asset written, with its source file: the manifest's asset rows
    /// (Vite emits them through rolldown; oj writes them itself).
    asset_rows: Mutex<Vec<(PathBuf, String)>>,
    /// Each client chunk renderChunk saw, by preliminary file name, with
    /// its module ids in order (the chunk's own handles on them): how the
    /// manifest orders a chunk's assets (see `manifest_module_assets`).
    chunk_modules: Mutex<HashMap<String, Vec<rolldown_common::ModuleId>>>,
    /// The sheets a generateBundle hook replaced (see `rename_sheet`): by
    /// the file oj wrote, the file that took its place and its text. Shared
    /// with the server's emitter, whose `?url` import of the same sheet
    /// names the replacement, as under Vite.
    renamed: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Every asset written, by the hash of its bytes: rolldown's file
    /// emitter keeps one asset per source for the files emitted without a
    /// `fileName` (a `?url` sheet, a chunk's sheet, a CSS `url()` file), so
    /// a second emit of the same bytes names the first one's file. While it
    /// builds, the shortest name wins; once output starts (renderChunk), the
    /// first does. oj writes a URL into its module as it emits, so it keeps
    /// the first name, and writes a second file only when a later emit has
    /// a shorter name (which rolldown would have renamed the first to).
    by_source: Mutex<HashMap<u64, String>>,
    worker_bundler: Mutex<Option<WorkerBundler>>,
    /// `worker.format` is "es": workers start as modules, not classic scripts.
    worker_module: std::sync::atomic::AtomicBool,
    /// Finished worker bundles, by entry (Vite's worker output cache).
    worker_codes: Mutex<HashMap<PathBuf, WorkerBundle>>,
    /// The worker entries in the order their bundles finished: the order
    /// Vite's worker cache lists them in the manifest's `_worker_` rows.
    worker_order: Mutex<Vec<PathBuf>>,
    /// Bundles in flight, by entry and the chain that asked: as in Vite, an
    /// unfinished bundle is never shared with another chain, which could be
    /// the one it waits on (a cycle between two workers the client imports).
    worker_bundling: Mutex<WorkerBundling>,
    /// Each chunk's `viteMetadata` as the generateBundle hooks left it
    /// when Vite's manifest plugin reads it, by the chunk's file: its
    /// `importedCss` and `importedAssets`, which the manifest row's `css`
    /// and `assets` list in that order (a hook's `importedAssets.delete(old);
    /// add(new)` ends a sheet it re-emitted last). See `set_chunk_metadata`.
    chunk_metadata: Mutex<crate::build::ChunkMetadata>,
    /// Worker files written to the output: the entries this emitter's
    /// bundles wrote, and the client's worker files a server emitter took
    /// over (`adopt_live_workers`).
    worker_files: Mutex<std::collections::HashSet<String>>,
    /// The first worker bundle that failed: the parent bundle reports it as a
    /// failed load of the worker, and the worker's own error is what Vite shows.
    worker_error: Mutex<Option<String>>,
    /// The `?url` sheets written since the last bundle's pruning, by the
    /// `?url` module's id with the URL written into it (see
    /// [`Emitter::prune_unused_url_sheets`]).
    url_sheets: Mutex<Vec<(String, String)>>,
    /// The `?url` sheet URLs a pruned bundle's chunks use: a later bundle
    /// on this emitter (the server's, sharing the client's) never removes
    /// their files.
    kept_url_sheets: Mutex<std::collections::HashSet<String>>,
    /// A `?url` sheet's source path by the sheet's file: Vite's
    /// `originalFileName` for the asset (css-post emits a `?url` sheet
    /// under `cleanUrl(id)`, the absolute path), which the bundle the hooks
    /// read carries and the manifest keys the row by.
    url_sheet_origins: Mutex<HashMap<String, String>>,
}

impl Emitter {
    pub fn new(client_dir: &Path, base: &str, styles: Arc<Styles>) -> Emitter {
        let minify = styles.minify_client;
        Emitter {
            out_dir: client_dir.to_path_buf(),
            assets_dir: client_dir.join("assets"),
            assets_sub: "assets".to_string(),
            base: base.to_string(),
            styles,
            written: Mutex::new(Default::default()),
            emitting: Mutex::new(Default::default()),
            css_urls: Mutex::new(Vec::new()),
            module_css: Mutex::new(HashMap::new()),
            chunk_sheets: Mutex::new(HashMap::new()),
            inherited: Mutex::new(HashMap::new()),
            inherited_assets: Mutex::new(HashMap::new()),
            asset_origins: Mutex::new(HashMap::new()),
            removed_pure: Mutex::new(HashMap::new()),
            pure_unfacaded_sheets: Mutex::new(Vec::new()),
            standalone: Mutex::new(HashMap::new()),
            asset_namer: Mutex::new(None),
            minify,
            server: false,
            emitted_css: Mutex::new(Vec::new()),
            module_assets: Mutex::new(HashMap::new()),
            asset_rows: Mutex::new(Vec::new()),
            chunk_modules: Mutex::new(HashMap::new()),
            renamed: Arc::default(),
            by_source: Mutex::new(HashMap::new()),
            worker_bundler: Mutex::new(None),
            worker_module: std::sync::atomic::AtomicBool::new(false),
            worker_codes: Mutex::new(HashMap::new()),
            worker_order: Mutex::new(Vec::new()),
            worker_bundling: Mutex::new(HashMap::new()),
            worker_files: Mutex::new(Default::default()),
            chunk_metadata: Mutex::new(HashMap::new()),
            worker_error: Mutex::new(None),
            url_sheets: Mutex::new(Vec::new()),
            kept_url_sheets: Mutex::new(Default::default()),
            url_sheet_origins: Mutex::new(HashMap::new()),
        }
    }

    /// Vite's css-post emits a `?url` stylesheet for a `__VITE_CSS_URL__`
    /// placeholder it finds in a rendered chunk's code: a `?url` import
    /// whose binding no chunk uses (its module tree-shaken, or kept for its
    /// imports' side effects with the unused export dropped) emits no sheet,
    /// so the sheet has no manifest row and no chunk lists it under
    /// `assets`. oj writes the sheet as the import loads (the module takes
    /// its URL as a string), so once the bundle is rendered the sheets whose
    /// URL no chunk of `codes` carries go: the file, its row, the record of
    /// it as the module's asset. A sheet of the same bytes as a chunk's
    /// sheet (which rolldown's emitter would have given the first name)
    /// stays. The sheets kept are remembered: a later bundle on this emitter
    /// (the server's, sharing the client's) prunes its own loads only and
    /// never removes a file the client's chunks use.
    pub fn prune_unused_url_sheets(&self, codes: &[&str]) {
        let records: Vec<(String, String)> = std::mem::take(&mut *self.url_sheets.lock().unwrap());
        if records.is_empty() {
            return;
        }
        // The URL as a string literal of the rendered code, whichever
        // quotes the printer chose (a minifier prints a template literal).
        let quoted = |url: &str| ['"', '\'', '`'].map(|q| format!("{q}{url}{q}"));
        let used: std::collections::HashSet<String> = records
            .iter()
            .filter(|(_, url)| {
                let forms = quoted(url);
                codes
                    .iter()
                    .any(|code| forms.iter().any(|form| code.contains(form.as_str())))
            })
            .map(|(_, url)| url.clone())
            .collect();
        let mut kept = self.kept_url_sheets.lock().unwrap();
        kept.extend(used.iter().cloned());
        for (id, url) in &records {
            if used.contains(url) {
                continue;
            }
            self.module_assets.lock().unwrap().remove(id);
            if kept.contains(url) {
                continue;
            }
            let file = self.file_of(url);
            let chunk_sheet = self
                .chunk_sheets
                .lock()
                .unwrap()
                .values()
                .any(|s| s.file == file);
            if chunk_sheet {
                continue;
            }
            self.emitted_css.lock().unwrap().retain(|u| u != url);
            self.asset_rows.lock().unwrap().retain(|(_, f)| *f != file);
            self.written.lock().unwrap().remove(&file);
            self.by_source.lock().unwrap().retain(|_, f| *f != file);
            for files in self.module_assets.lock().unwrap().values_mut() {
                files.retain(|f| *f != file);
            }
            let _ = std::fs::remove_file(self.out_dir.join(&file));
        }
    }

    /// The finished worker bundles' code, for [`Emitter::prune_unused_url_sheets`]
    /// of the bundle that holds them.
    pub fn worker_bundle_codes(&self) -> Vec<String> {
        self.worker_codes
            .lock()
            .unwrap()
            .values()
            .map(|b| b.code.clone())
            .collect()
    }

    /// The build's worker bundler; `module` when `worker.format` is "es".
    pub fn set_worker_bundler(&self, bundler: WorkerBundler, module: bool) {
        *self.worker_bundler.lock().unwrap() = Some(bundler);
        self.worker_module
            .store(module, std::sync::atomic::Ordering::SeqCst);
    }

    /// Why a worker bundle failed, when one did.
    pub fn worker_error(&self) -> Option<String> {
        self.worker_error.lock().unwrap().clone()
    }

    fn worker_is_module(&self) -> bool {
        self.worker_module.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn css_urls(&self) -> Vec<String> {
        self.css_urls.lock().unwrap().clone()
    }

    /// The environment's `build.assetsDir` (`static`, a nested `static/js`,
    /// or `` for the output root), in place of Vite's default `assets`: the
    /// emitted files and the chunks' sheets go there (Vite's default
    /// `assetFileNames` is `path.posix.join(assetsDir, "[name]-[hash][extname]")`).
    pub fn with_assets_dir(mut self, dir: &str) -> Emitter {
        let dir = dir.trim_matches('/');
        self.assets_dir = if dir.is_empty() {
            self.out_dir.clone()
        } else {
            self.out_dir.join(dir)
        };
        self.assets_sub = dir.to_string();
        self
    }

    /// A server bundle's own emitter, writing under `server_dir` and
    /// minifying under ssr's `cssMinify`, for an environment whose
    /// `build.emitAssets` is on.
    pub fn for_server(server_dir: &Path, base: &str, styles: Arc<Styles>) -> Emitter {
        let minify = styles.minify_ssr;
        Emitter {
            minify,
            server: true,
            ..Emitter::new(server_dir, base, styles)
        }
    }

    /// Whether a server bundle on this emitter writes its sheets.
    /// A written stylesheet a generateBundle hook edited in place: the file
    /// takes the hook's text under its name.
    pub fn overwrite_sheet(&self, file: &str, text: &str) {
        let out_dir = self.out_dir.as_path();
        let _ = std::fs::write(out_dir.join(file), text);
    }

    /// The sheets `client`'s generateBundle hooks replaced name their
    /// replacements here too (see `rename_sheet`).
    pub fn sharing_renames(mut self, client: &Emitter) -> Emitter {
        self.renamed = Arc::clone(&client.renamed);
        self
    }

    pub fn is_server(&self) -> bool {
        self.server
    }

    /// `output.assetFileNames` for the sheets written here.
    pub fn set_asset_namer(&self, namer: Option<AssetNamer>) {
        *self.asset_namer.lock().unwrap() = namer;
    }

    /// Every client stylesheet written so far, by the modules it holds: each
    /// CSS module and the file of its chunk's sheet (a plugin's standalone
    /// sheet by its module), relative to the client's output directory.
    pub fn sheet_files(&self) -> Vec<(PathBuf, String)> {
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        for sheet in self.chunk_sheets.lock().unwrap().values() {
            for module in &sheet.modules {
                files.push((module.clone(), sheet.file.clone()));
            }
        }
        for (source, url) in self.standalone.lock().unwrap().iter() {
            files.push((source.clone(), self.file_of(url)));
        }
        files.sort();
        files
    }

    /// The chunks' stylesheets for the bundle hooks and the manifest: by
    /// module, with what each chunk took over from the pure CSS chunks it
    /// imported.
    pub fn chunk_sheets(&self) -> crate::build::ChunkSheets {
        crate::build::ChunkSheets::new(self.sheet_files())
            .with_inherited(self.inherited.lock().unwrap().clone())
            .with_inherited_assets(self.inherited_assets.lock().unwrap().clone())
            .with_assets(
                self.manifest_module_assets(),
                self.asset_rows.lock().unwrap().clone(),
            )
            .with_chunk_metadata(self.chunk_metadata.lock().unwrap().clone())
            .with_workers(self.worker_manifest_rows(), self.worker_asset_files())
            .with_pure_sheets(self.pure_unfacaded_sheets.lock().unwrap().clone())
            .with_asset_origins(self.asset_origins.lock().unwrap().clone())
            .with_sheet_origins(self.sheet_origins())
    }

    /// Each sheet's `originalFileNames` as the bundle the hooks read lists
    /// them (Vite's css-post emits a chunk's sheet under the chunk's facade,
    /// root-relative, and a `?url` sheet under its own absolute path; a
    /// sheet without one, a facade-less chunk's, has none): by file, the
    /// names sorted, as rolldown merges those of one asset emitted twice.
    pub fn sheet_origins(&self) -> HashMap<String, Vec<String>> {
        let mut origins: HashMap<String, Vec<String>> = HashMap::new();
        for sheet in self.chunk_sheets.lock().unwrap().values() {
            if let Some(origin) = &sheet.origin {
                let names = origins.entry(sheet.file.clone()).or_default();
                if !names.contains(origin) {
                    names.push(origin.clone());
                }
            }
        }
        for (file, origin) in self.url_sheet_origins.lock().unwrap().iter() {
            let names = origins.entry(file.clone()).or_default();
            if !names.contains(origin) {
                names.push(origin.clone());
            }
        }
        for names in origins.values_mut() {
            names.sort();
        }
        origins
    }

    /// An original file name a hook gave the emitted asset `file` (see
    /// `asset_origins`).
    pub fn add_asset_origin(&self, file: &str, original: &str) {
        let mut origins = self.asset_origins.lock().unwrap();
        let names = origins.entry(file.to_string()).or_default();
        if !names.iter().any(|n| n == original) {
            names.push(original.to_string());
        }
    }

    /// The manifest rows of the worker bundles, as Vite's worker cache adds
    /// them after the sorted rows (`getChunkManifest`): `_worker_<file>`,
    /// with the entry's source, its file, the sheets and assets its modules
    /// emitted, `isWorkerEntry`, its name, `isDynamicEntry` and `isWorker`,
    /// in the order the bundles were made.
    pub fn worker_manifest_rows(&self) -> Vec<(String, serde_json::Value)> {
        let codes = self.worker_codes.lock().unwrap();
        let root = self.styles.root();
        self.worker_order
            .lock()
            .unwrap()
            .iter()
            .filter_map(|entry| codes.get(entry))
            .map(|bundle| {
                let mut row = serde_json::Map::new();
                let src = crate::build::chunk_source_key(bundle.entry.to_str(), root)
                    .unwrap_or_else(|| bundle.entry.to_string_lossy().into_owned());
                row.insert("src".into(), src.into());
                row.insert("file".into(), bundle.file_name.clone().into());
                if !bundle.css.is_empty() {
                    row.insert("css".into(), bundle.css.clone().into());
                }
                if !bundle.assets.is_empty() {
                    row.insert("assets".into(), bundle.assets.clone().into());
                }
                row.insert("isWorkerEntry".into(), true.into());
                row.insert("name".into(), bundle.name.clone().into());
                row.insert("isDynamicEntry".into(), false.into());
                row.insert("isWorker".into(), true.into());
                (
                    format!("_worker_{}", bundle.file_name),
                    serde_json::Value::Object(row),
                )
            })
            .collect()
    }

    /// The files the worker bundles emitted (their rows list them; Vite
    /// gives them no row of their own).
    pub fn worker_asset_files(&self) -> std::collections::HashSet<String> {
        self.worker_codes
            .lock()
            .unwrap()
            .values()
            .flat_map(|b| b.assets.iter().chain(b.css.iter()).cloned())
            .collect()
    }

    /// The assets written for the modules `ids` (each module's
    /// `importedAssets`), first emit first, each once.
    pub fn assets_of_modules<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let assets = self.module_assets.lock().unwrap();
        let mut files: Vec<String> = Vec::new();
        for id in ids {
            for file in assets.get(id).into_iter().flatten() {
                if !files.contains(file) {
                    files.push(file.clone());
                }
            }
        }
        files
    }

    /// The written assets by module, for the manifest's chunk rows, in the
    /// order Vite's `importedAssets` collects them in a chunk's renderChunk:
    /// vite:asset's hook first (the files the chunk's JS imports, in module
    /// order), then css-post's for each `?url` sheet (the sheet's own
    /// `url()` files, then the sheet), then the chunk sheet's `url()` files.
    /// A chunk renderChunk saw holds its assets, so ordered, under its first
    /// module; the manifest reads a chunk's modules in order (build.rs
    /// `ChunkSheets::assets_of`), so a `?url` sheet stays ahead of the chunk
    /// sheet's files whichever module came first. The map other readers use
    /// (`assets_of_modules`) is left as noted. The generateBundle hooks
    /// read these as the chunks' `importedAssets`; what they leave comes
    /// back through `set_chunk_metadata`, and the manifest reads that.
    fn manifest_module_assets(&self) -> HashMap<String, Vec<String>> {
        let mut assets = self.module_assets.lock().unwrap().clone();
        let chunks = self.chunk_modules.lock().unwrap().clone();
        let sheets = self.chunk_sheets.lock().unwrap();
        // The chunks hold disjoint modules, so their order here is moot.
        for (chunk, modules) in &chunks {
            let Some(first) = modules.first() else {
                continue;
            };
            let modules: Vec<&str> = modules.iter().map(|m| m.as_str()).collect();
            let sheet_modules: Vec<String> = sheets
                .get(chunk)
                .map(|s| {
                    s.modules
                        .iter()
                        .map(|m| m.to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            let url_sheet = |id: &str| {
                let clean = id.split(['?', '#']).next().unwrap_or(id);
                is_style_path(clean) && oj_server::has_word_param(id, "url")
            };
            let mut ordered: Vec<String> = Vec::new();
            let mut push = |files: Option<&Vec<String>>| {
                for file in files.into_iter().flatten() {
                    if !ordered.contains(file) {
                        ordered.push(file.clone());
                    }
                }
            };
            for &id in &modules {
                if !url_sheet(id) && !sheet_modules.iter().any(|m| m == id) {
                    push(assets.get(id));
                }
            }
            for &id in &modules {
                if url_sheet(id) {
                    push(assets.get(id));
                }
            }
            for id in &sheet_modules {
                push(assets.get(id));
            }
            for &id in &modules {
                assets.remove(id);
            }
            if !ordered.is_empty() {
                assets.insert(first.as_str().to_string(), ordered);
            }
        }
        assets
    }

    /// A chunk's `importedCss` and `importedAssets` as the generateBundle
    /// hooks left them for the manifest (see `chunk_metadata`): the chunk's
    /// manifest row lists them so, whatever the records say.
    pub fn set_chunk_metadata(&self, chunk: &str, css: Vec<String>, assets: Vec<String>) {
        self.chunk_metadata
            .lock()
            .unwrap()
            .insert(chunk.to_string(), (css, assets));
    }

    /// The output-relative file a URL this emitter returned names.
    pub fn written_file(&self, url: &str) -> String {
        self.file_of(url)
    }

    /// Every stylesheet written so far with its text (the chunks' sheets,
    /// the `?url` ones, a plugin's own), by file under the output directory,
    /// sorted: the assets the generateBundle hooks' bundle carries for them.
    pub fn sheet_assets(&self) -> Vec<(String, String)> {
        let out_dir = self.out_dir.as_path();
        let mut files = self.css_file_names();
        files.dedup();
        files
            .into_iter()
            .filter_map(|file| {
                let text = std::fs::read_to_string(out_dir.join(&file)).ok()?;
                Some((file, text))
            })
            .collect()
    }

    /// Every other file written so far (a `?url` import's, a sheet's
    /// `url()`'s, a worker entry), each once, sorted by file, with its bytes:
    /// the assets the generateBundle hooks' bundle carries for them, named
    /// after their sources as Vite's asset plugin emits them (a file written
    /// under a name alone, a worker entry or a hook's own re-emit, has no
    /// name). The sheets are [`Emitter::sheet_assets`]'s.
    pub fn emitted_assets(&self) -> Vec<crate::build::EmittedAssetEntry> {
        let out_dir = self.out_dir.as_path();
        let root = self.styles.root();
        let sheets: std::collections::HashSet<String> = self.css_file_names().into_iter().collect();
        let mut entries: std::collections::BTreeMap<String, crate::build::EmittedAssetEntry> =
            Default::default();
        let mut record = |file: &str, source: Option<&Path>| {
            if sheets.contains(file) || entries.contains_key(file) {
                return;
            }
            let Ok(bytes) = std::fs::read(out_dir.join(file)) else {
                return;
            };
            // A re-emitted sheet's row source is `_<file>`, no file of the
            // app's (see `write_as`): no name.
            let named = source.filter(|s| !s.to_string_lossy().starts_with('_'));
            entries.insert(
                file.to_string(),
                crate::build::EmittedAssetEntry {
                    file: file.to_string(),
                    names: named
                        .and_then(|s| s.file_name())
                        .map(|n| vec![n.to_string_lossy().into_owned()])
                        .unwrap_or_default(),
                    // Root-relative, climbing out of the root as Vite's
                    // `path.relative(root, file)` does for a dependency's
                    // file: the manifest keys the asset by this name.
                    original_file_names: named
                        .map(|s| vec![crate::build::root_relative(root, &s.to_string_lossy())])
                        .unwrap_or_default(),
                    source: bytes,
                },
            );
        };
        for (source, file) in self.asset_rows.lock().unwrap().iter() {
            record(file, Some(source));
        }
        let mut workers: Vec<String> = self.worker_files.lock().unwrap().iter().cloned().collect();
        workers.sort();
        for file in &workers {
            record(file, None);
        }
        entries.into_values().collect()
    }

    /// Whether `source`, an asset's source as a hook handed it back, is the
    /// bytes of the file `old` this emitter wrote (the text itself, or the
    /// lookup's base64 marker form for a binary file).
    pub fn asset_has_source(&self, old: &str, source: &str) -> bool {
        let Ok(bytes) = std::fs::read(self.out_dir.join(old)) else {
            return false;
        };
        match source.strip_prefix("\0base64:") {
            Some(encoded) => {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .is_ok_and(|decoded| decoded == bytes)
            }
            None => source.as_bytes() == bytes,
        }
    }

    /// A written asset a generateBundle hook deleted from the bundle and
    /// emitted again under `new` (rolldown writes it from the bundle): the
    /// modules' asset records name `new`, as the hook's edits to the
    /// chunks' `importedAssets` would under Vite, the file's own manifest
    /// row goes (the hook's emit has no original file name, as Vite's
    /// manifest then has no row for it), and the old file goes.
    pub fn rename_asset(&self, old: &str, new: &str) {
        for files in self.module_assets.lock().unwrap().values_mut() {
            rename_in_list(files, old, new);
        }
        self.asset_rows
            .lock()
            .unwrap()
            .retain(|(_, file)| file != old);
        for file in self.by_source.lock().unwrap().values_mut() {
            if file == old {
                *file = new.to_string();
            }
        }
        let mut written = self.written.lock().unwrap();
        written.remove(old);
        written.insert(new.to_string());
        drop(written);
        let _ = std::fs::remove_file(self.out_dir.join(old));
    }

    /// A written asset a generateBundle hook deleted from the bundle: the
    /// file and every record of it go.
    pub fn remove_asset(&self, old: &str) {
        for files in self.module_assets.lock().unwrap().values_mut() {
            files.retain(|file| file != old);
        }
        self.asset_rows
            .lock()
            .unwrap()
            .retain(|(_, file)| file != old);
        self.by_source.lock().unwrap().retain(|_, file| file != old);
        self.written.lock().unwrap().remove(old);
        let _ = std::fs::remove_file(self.out_dir.join(old));
    }

    /// A written stylesheet a generateBundle hook replaced with an emit of
    /// its own (@stylexjs/unplugin re-emits the sheet it appended to under a
    /// new hash and drops the old one): every record of `old` names `new`,
    /// and the old file goes; the new one rolldown writes from the bundle.
    /// The hook's asset stands in the manifest (Vite lists it under
    /// `_<file>`, the source's own row gone with the asset it named).
    pub fn rename_sheet(&self, old: &str, new: &str, source: &str) {
        let out_dir = self.out_dir.as_path();
        self.renamed
            .lock()
            .unwrap()
            .insert(old.to_string(), (new.to_string(), source.to_string()));
        let old_url = format!("{}{old}", self.base);
        let new_url = format!("{}{new}", self.base);
        let rename_url = |url: &mut String| {
            if *url == old_url {
                *url = new_url.clone();
            }
        };
        let rename_file = |file: &mut String| {
            if file == old {
                *file = new.to_string();
            }
        };
        for sheet in self.chunk_sheets.lock().unwrap().values_mut() {
            rename_file(&mut sheet.file);
            rename_url(&mut sheet.url);
        }
        {
            let mut origins = self.url_sheet_origins.lock().unwrap();
            if let Some(origin) = origins.remove(old) {
                origins.entry(new.to_string()).or_insert(origin);
            }
        }
        for files in self.inherited.lock().unwrap().values_mut() {
            rename_in_list(files, old, new);
        }
        for files in self.removed_pure.lock().unwrap().values_mut() {
            rename_in_list(files, old, new);
        }
        for files in self.module_assets.lock().unwrap().values_mut() {
            rename_in_list(files, old, new);
        }
        self.emitted_css
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(&rename_url);
        self.standalone
            .lock()
            .unwrap()
            .values_mut()
            .for_each(&rename_url);
        self.css_urls
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(&rename_url);
        self.asset_rows
            .lock()
            .unwrap()
            .retain(|(_, file)| file != old);
        self.written.lock().unwrap().insert(new.to_string());
        self.by_source
            .lock()
            .unwrap()
            .values_mut()
            .for_each(&rename_file);
        let _ = std::fs::remove_file(out_dir.join(old));
    }

    fn file_of(&self, url: &str) -> String {
        let file = url.strip_prefix(self.base.as_str()).unwrap_or(url);
        file.trim_start_matches('/').to_string()
    }
}

/// `old` in a record's list of files becomes `new`, in its place (where
/// the manifest lists it is the hooks' own order, see
/// `Emitter::set_chunk_metadata`); a list already naming `new` drops `old`.
fn rename_in_list(files: &mut Vec<String>, old: &str, new: &str) {
    if !files.iter().any(|f| f == old) {
        return;
    }
    if files.iter().any(|f| f == new) {
        files.retain(|f| f != old);
    } else {
        for file in files.iter_mut().filter(|f| *f == old) {
            *file = new.to_string();
        }
    }
}

impl Emitter {
    /// Links the sheets the page gets render-blocking, in the order Vite's
    /// css-post collects them: the written client bundle's entry chunk and
    /// what it reaches by static imports (dependencies first), each chunk's
    /// own sheet and those it took over; `every` links every chunk's sheet
    /// in that order instead (no Start manifest plugin lists a route's).
    /// A plugin's standalone sheets follow.
    pub fn link_sheets(&self, outputs: &[rolldown_common::Output], every: bool) {
        use rolldown_common::Output;
        let chunks: Vec<&rolldown_common::OutputChunk> = outputs
            .iter()
            .filter_map(|o| match o {
                Output::Chunk(c) => Some(&**c),
                Output::Asset(_) => None,
            })
            .collect();
        let imports: HashMap<String, Vec<String>> = chunks
            .iter()
            .map(|c| {
                (
                    c.filename.to_string(),
                    c.imports.iter().map(|i| i.to_string()).collect(),
                )
            })
            .collect();
        let entries: Vec<String> = chunks
            .iter()
            .filter(|c| every || c.is_entry)
            .map(|c| c.filename.to_string())
            .collect();
        let by_file: HashMap<&str, &rolldown_common::OutputChunk> =
            chunks.iter().map(|c| (c.filename.as_str(), *c)).collect();
        let sheets = self.chunk_sheets.lock().unwrap();
        let inherited = self.inherited.lock().unwrap();
        let mut urls: Vec<String> = Vec::new();
        let mut push = |url: String| {
            if !urls.contains(&url) {
                urls.push(url);
            }
        };
        for file in crate::build::ordered_sync_chunks(&entries, &imports) {
            let Some(chunk) = by_file.get(file.as_str()) else {
                continue;
            };
            let prelim = chunk.preliminary_filename.as_str();
            for file in inherited.get(prelim).into_iter().flatten() {
                push(format!("{}{file}", self.base));
            }
            if let Some(sheet) = sheets.get(prelim) {
                push(sheet.url.clone());
            }
        }
        let mut standalone: Vec<String> =
            self.standalone.lock().unwrap().values().cloned().collect();
        standalone.sort();
        for url in standalone {
            push(url);
        }
        *self.css_urls.lock().unwrap() = urls;
    }

    /// Each written chunk and the sheets it loads (its own, then those it
    /// took over), by the chunks' final file names: what a dynamic import's
    /// preload list names for the chunk.
    pub fn chunk_css(&self, outputs: &[rolldown_common::Output]) -> Vec<(String, String)> {
        let sheets = self.chunk_sheets.lock().unwrap();
        let inherited = self.inherited.lock().unwrap();
        let mut out = Vec::new();
        for o in outputs {
            let rolldown_common::Output::Chunk(chunk) = o else {
                continue;
            };
            let prelim = chunk.preliminary_filename.as_str();
            if let Some(sheet) = sheets.get(prelim) {
                out.push((chunk.filename.to_string(), sheet.file.clone()));
            }
            for file in inherited.get(prelim).into_iter().flatten() {
                out.push((chunk.filename.to_string(), file.clone()));
            }
        }
        out
    }

    /// The pattern an asset named `name` (a sheet's with its `.css`, a
    /// file's its base name) is written under: Vite's default, the app's
    /// `assetFileNames`, or what its function answers for the asset, given
    /// as Vite's `PreRenderedAsset` (its `originalFileName` the chunk
    /// sheet's facade or the file's path relative to the root, a `?url`
    /// sheet's own absolute path; binary `source` goes as text).
    async fn asset_pattern(
        &self,
        name: &str,
        original: Option<&str>,
        source: &[u8],
    ) -> Result<String, String> {
        let namer = match self.asset_namer.lock().unwrap().as_ref() {
            None => return Ok(self.default_asset_pattern()),
            Some(AssetNamer::Pattern(p)) => return Ok(p.clone()),
            Some(AssetNamer::Host(host, handle)) => (Arc::clone(host), *handle),
        };
        let (host, handle) = namer;
        let asset = serde_json::json!([{
            "type": "asset",
            "name": name,
            "names": [name],
            "originalFileName": original,
            "originalFileNames": original.into_iter().collect::<Vec<_>>(),
            "source": String::from_utf8_lossy(source),
        }]);
        let pattern = host.call_start_fn(handle, &asset).await?;
        pattern.as_str().map(str::to_string).ok_or_else(|| {
            format!("output.assetFileNames returned {pattern}, not a file name pattern")
        })
    }

    /// Vite's default `assetFileNames` under the environment's `assetsDir`.
    fn default_asset_pattern(&self) -> String {
        oj_config::assets_dir_path(&self.assets_sub, "[name]-[hash][extname]")
    }

    /// [`Self::asset_pattern`] where no host can be asked (a synchronous
    /// caller): the config's pattern, or Vite's default where the app
    /// named a function.
    fn asset_pattern_sync(&self) -> String {
        match self.asset_namer.lock().unwrap().as_ref() {
            Some(AssetNamer::Pattern(p)) => p.clone(),
            _ => self.default_asset_pattern(),
        }
    }

    /// Vite's css-post renderChunk for `chunk`: its CSS modules' sheets as
    /// one file named after the chunk (the entry's after its base name,
    /// `index.css`; a group's `dir/name` keeps its directory), hashed by its
    /// content and written under `assetFileNames`. The sheet's file, or None
    /// for a chunk with no CSS. `js_empty`: the chunk rendered no JS, which
    /// with no exports and only plain CSS modules makes it a pure CSS chunk.
    pub async fn chunk_sheet(
        &self,
        chunk: &rolldown_common::RollupRenderedChunk,
        js_empty: bool,
    ) -> Result<Option<String>, String> {
        {
            let mut chunks = self.chunk_modules.lock().unwrap();
            if !chunks.contains_key(chunk.filename.as_str()) {
                chunks.insert(chunk.filename.to_string(), chunk.module_ids.clone());
            }
        }
        if let Some(file) = self.chunk_sheet_name(chunk.filename.as_str()) {
            return Ok(Some(file));
        }
        let mut css = String::new();
        let mut modules: Vec<PathBuf> = Vec::new();
        let mut pure = chunk.exports.is_empty();
        {
            let module_css = self.module_css.lock().unwrap();
            for id in &chunk.module_ids {
                let id: &str = id.as_ref();
                let path = Path::new(id.split(['?', '#']).next().unwrap_or(id));
                // vite:css-post reads a chunk's sheet off each module's own
                // id: a `?url`, `?inline` or `?raw` module of a sheet
                // carries none (the asset plugin, or an inlined string,
                // answered it), and a `?transform-only` one's compile went
                // into the `?url` asset, so it is passed over. oj keyed the
                // sheets by path, and a chunk holding `x.css?url` and
                // `x.css?transform-only` took the sheet of `x.css` twice
                // (Lovable's app-boot sheet carried Partners.css twice over).
                let query = id.split_once('?').map(|(_, q)| q).unwrap_or("");
                let has_param = |name: &str| query.split('&').any(|p| p == name);
                let transform_only = has_param("transform-only");
                let asset_module = ["url", "inline", "raw"].iter().any(|p| has_param(p));
                match module_css.get(path) {
                    Some(_) if transform_only => {}
                    Some(sheet) if !asset_module => {
                        // A CSS module's class map is JS the chunk keeps.
                        if is_css_module(&path.to_string_lossy()) {
                            pure = false;
                        }
                        // The modules' sheets as compiled: the chunk's sheet
                        // is finished whole below, as Vite's finalizeCss runs
                        // on the concatenation.
                        css.push_str(sheet);
                        modules.push(path.to_path_buf());
                    }
                    _ if !(js_empty && !chunk.is_entry) => pure = false,
                    _ => {}
                }
            }
        }
        if modules.is_empty() {
            return Ok(None);
        }
        let css = self.finalize_sheet(chunk.name.as_str(), css)?;
        let facade_is_css = chunk
            .facade_module_id
            .as_ref()
            .is_some_and(|f| is_style_path(f.as_str().split('?').next().unwrap_or("")));
        let stem = chunk_sheet_stem(chunk.name.as_str(), chunk.is_entry, facade_is_css);
        // The same bytes written already (a `?url` import of a sheet the
        // chunk also holds plainly, another chunk's identical sheet): the
        // emitter dedupes by source, and in renderChunk the first name
        // stays (Lovable's Partners chunk sheet is `Partners-<hash>.css`,
        // the `?url` asset's name, not `PartnersProgramSteps-<hash>.css`).
        let key = source_hash(css.as_bytes());
        let existing = self.by_source.lock().unwrap().get(&key).cloned();
        // Vite's css-post emits the sheet with the chunk's facade as
        // `originalFileName` (getChunkOriginalFileName: the facade id
        // relative to the root, NULs dropped), none without one: the app's
        // `assetFileNames` reads it, the hooks' bundle lists it.
        let original = chunk.facade_module_id.as_ref().map(|f| {
            let clean: String = f.as_str().chars().filter(|c| *c != '\0').collect();
            crate::build::root_relative(self.styles.root(), &clean)
        });
        let file = match existing {
            Some(file) => file,
            None => {
                let pattern = self
                    .asset_pattern(&format!("{stem}.css"), original.as_deref(), css.as_bytes())
                    .await?;
                let file = crate::build::render_asset_name(
                    Some(&pattern),
                    &sanitize_file_name(&stem),
                    &crate::build::css_asset_hash(&css),
                    "css",
                );
                let out_dir = self.out_dir.as_path();
                let dest = out_dir.join(&file);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                if !dest.is_file() {
                    std::fs::write(&dest, css.as_bytes())
                        .map_err(|e| format!("{}: {e}", dest.display()))?;
                }
                let kept = self
                    .by_source
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_insert_with(|| file.clone())
                    .clone();
                // Another chunk's identical sheet got there first meanwhile.
                if kept != file {
                    let _ = std::fs::remove_file(&dest);
                }
                kept
            }
        };
        // Another renderChunk of the same chunk got there first: its sheet
        // stands.
        let mut sheets = self.chunk_sheets.lock().unwrap();
        let sheet = sheets
            .entry(chunk.filename.to_string())
            .or_insert_with(|| ChunkSheet {
                chunk: chunk.filename.to_string(),
                url: format!("{}{file}", self.base),
                file,
                modules,
                pure,
                origin: original,
            });
        Ok(Some(sheet.file.clone()))
    }

    /// Vite's finalizeCss for a chunk's concatenated sheet: `@import` and
    /// `@charset` hoisted, minified once under the environment's cssMinify
    /// (then ending in a newline, as Vite adds the one lightningcss leaves
    /// out); as written otherwise.
    fn finalize_sheet(&self, name: &str, css: String) -> Result<String, String> {
        let css = if css.contains("@import") || css.contains("@charset") {
            oj_css::hoist_at_rules(&css)
        } else {
            css
        };
        if !self.minify || css.is_empty() {
            return Ok(css);
        }
        Ok(format!(
            "{}\n",
            self.styles
                .minify(Path::new(&format!("{name}.css")), &css)?
        ))
    }

    /// The sheet renderChunk wrote for the chunk with preliminary file name
    /// `chunk`, if any (vite:css-post's augmentChunkHash names it).
    pub fn chunk_sheet_name(&self, chunk: &str) -> Option<String> {
        self.chunk_sheets
            .lock()
            .unwrap()
            .get(chunk)
            .map(|s| s.file.clone())
    }

    /// Vite's css-post generateBundle for the pure CSS chunks: each is
    /// dropped from `bundle` (its map with it), the chunks that imported it
    /// lose the import (the statement from their code, the file from their
    /// `imports`) and take over its sheet, which their preload lists and
    /// `viteMetadata.importedCss` then name, and its assets (the sheet's
    /// `url()` files), which their `importedAssets` then name.
    pub fn drop_pure_chunks(&self, bundle: &mut Vec<rolldown_common::Output>) {
        use rolldown_common::Output;
        let pure_prelims: std::collections::HashSet<String> = {
            let sheets = self.chunk_sheets.lock().unwrap();
            sheets
                .values()
                .filter(|s| s.pure)
                .map(|s| s.chunk.clone())
                .collect()
        };
        if pure_prelims.is_empty() {
            return;
        }
        // Final file name -> preliminary, and the pure chunks' final names.
        let mut prelim_of: HashMap<String, String> = HashMap::new();
        let mut pure_files: Vec<String> = Vec::new();
        for o in bundle.iter() {
            if let Output::Chunk(c) = o {
                prelim_of.insert(c.filename.to_string(), c.preliminary_filename.clone());
                if pure_prelims.contains(&c.preliminary_filename) {
                    pure_files.push(c.filename.to_string());
                    // A pure chunk shared by its importers (no facade) has
                    // its sheet keyed `_<file>` in the manifest, as css-post
                    // names an asset with no original file name.
                    if c.facade_module_id.is_none() {
                        if let Some(sheet) = self.chunk_sheet_name(&c.preliminary_filename) {
                            self.pure_unfacaded_sheets.lock().unwrap().push(sheet);
                        }
                    }
                }
            }
        }
        if pure_files.is_empty() {
            return;
        }
        let basenames: Vec<String> = pure_files
            .iter()
            .map(|f| regex::escape(f.rsplit('/').next().unwrap_or(f)))
            .collect();
        let empty_import = regex::Regex::new(&format!(
            r#"\bimport\s*["'][^"']*(?:{})["'];"#,
            basenames.join("|")
        ))
        .expect("a file-name alternation is a valid pattern");
        // Each pure chunk's `importedAssets` as its manifest row would list
        // them (its sheet's url() files, as the hooks left them), to hand
        // to its importers with the sheet.
        let pure_assets: HashMap<String, Vec<String>> = {
            let view = self.chunk_sheets();
            bundle
                .iter()
                .filter_map(|o| match o {
                    Output::Chunk(c) if pure_prelims.contains(&c.preliminary_filename) => {
                        Some((c.preliminary_filename.clone(), view.assets_of(c)))
                    }
                    _ => None,
                })
                .collect()
        };
        let mut inherited = self.inherited.lock().unwrap();
        let mut inherited_assets = self.inherited_assets.lock().unwrap();
        let sheets = self.chunk_sheets.lock().unwrap();
        {
            // What each dropped chunk brought: a chunk importing it with
            // `import()` keeps the statement, and the preload helper reads
            // its sheets off this record (Vite's removedPureCssFilesCache).
            let mut removed = self.removed_pure.lock().unwrap();
            for file in &pure_files {
                let Some(prelim) = prelim_of.get(file) else {
                    continue;
                };
                let mut css: Vec<String> = Vec::new();
                if let Some(sheet) = sheets.get(prelim) {
                    css.push(sheet.file.clone());
                }
                for inherited_file in inherited.get(prelim).cloned().unwrap_or_default() {
                    if !css.contains(&inherited_file) {
                        css.push(inherited_file);
                    }
                }
                removed.insert(file.clone(), css);
            }
        }
        for o in bundle.iter_mut() {
            let Output::Chunk(chunk) = o else { continue };
            let names_one = |files: &[arcstr::ArcStr]| {
                files.iter().any(|i| pure_files.contains(&i.to_string()))
            };
            if !names_one(&chunk.imports) && !names_one(&chunk.dynamic_imports) {
                continue;
            }
            let chunk = Arc::make_mut(chunk);
            // The chunk's own `import()` of a dropped chunk stays in its
            // code for the preload helper to rewrite; the file leaves the
            // chunk's list, as the manifest's dynamicImports never names a
            // chunk the bundle lost.
            chunk
                .dynamic_imports
                .retain(|import| !pure_files.contains(&import.to_string()));
            let mut took: Vec<String> = Vec::new();
            let mut took_assets: Vec<String> = Vec::new();
            chunk.imports.retain(|import| {
                let import = import.to_string();
                if !pure_files.contains(&import) {
                    return true;
                }
                if let Some(prelim) = prelim_of.get(&import) {
                    if let Some(sheet) = sheets.get(prelim) {
                        took.push(sheet.file.clone());
                    }
                    for file in inherited.get(prelim).cloned().unwrap_or_default() {
                        took.push(file);
                    }
                    took_assets.extend(pure_assets.get(prelim).cloned().unwrap_or_default());
                }
                false
            });
            let mine = inherited
                .entry(chunk.preliminary_filename.clone())
                .or_default();
            for file in took {
                if !mine.contains(&file) {
                    mine.push(file);
                }
            }
            if !took_assets.is_empty() {
                let mine = inherited_assets
                    .entry(chunk.preliminary_filename.clone())
                    .or_default();
                for file in took_assets {
                    if !mine.contains(&file) {
                        mine.push(file);
                    }
                }
            }
            // Vite's css-post (getEmptyChunkReplacer) leaves a comment the
            // length of the statement in its place, so nothing after it
            // moves under the chunk's sourcemap.
            chunk.code = empty_import
                .replace_all(&chunk.code, |m: &regex::Captures| {
                    format!(
                        "/* empty css {}*/",
                        " ".repeat(m[0].len().saturating_sub(15))
                    )
                })
                .into_owned();
        }
        let pure_maps: Vec<String> = pure_files.iter().map(|f| format!("{f}.map")).collect();
        bundle.retain(|o| match o {
            Output::Chunk(c) => !pure_files.contains(&c.filename.to_string()),
            // A dropped chunk's sourcemap goes with it.
            Output::Asset(a) => !pure_maps.contains(&a.filename.to_string()),
        });
    }

    /// The pure CSS chunks [`Self::drop_pure_chunks`] dropped, by final file
    /// name, with their sheets.
    pub fn removed_pure_css(&self) -> HashMap<String, Vec<String>> {
        self.removed_pure.lock().unwrap().clone()
    }

    /// `path` relative to the app's root with `/` separators, as Vite
    /// writes an emitted asset's `originalFileName`; None for a file
    /// outside the root or a virtual one.
    fn root_relative(&self, path: &Path) -> Option<String> {
        let text = path.to_string_lossy();
        if text.contains('\0') {
            return None;
        }
        path.strip_prefix(self.styles.root())
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
    }

    /// The emitted name of the file at `path` as Vite's `emitFile` takes it
    /// (`path.basename(file)`: the directory is not the name's).
    fn emitted_name(path: &Path) -> String {
        path.file_name()
            .map(|n| n.to_string_lossy().trim_start_matches('\0').to_string())
            .unwrap_or_default()
    }

    /// Writes `bytes` as the file at `path` names it, content-hashed and
    /// named through `output.assetFileNames` (every emitted file goes
    /// through it under Vite: an image, a font, a `?url` sheet, a sheet's
    /// `url()` target); its URL. `original` is Vite's `originalFileName`
    /// for the asset, which the app's `assetFileNames` function reads.
    async fn write(
        &self,
        path: &Path,
        bytes: &[u8],
        original: Option<String>,
    ) -> Result<String, String> {
        let pattern = self
            .asset_pattern(&Self::emitted_name(path), original.as_deref(), bytes)
            .await?;
        self.write_as(path, bytes, &pattern)
    }

    /// [`Self::write`] under `pattern`, already resolved.
    fn write_as(&self, path: &Path, bytes: &[u8], pattern: &str) -> Result<String, String> {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Through rolldown's sanitizeFileName (Rollup's), as every emitted
        // name goes: `@ ( ) ~ ! '` and a space stay.
        let stem = sanitize_file_name(
            &path
                .file_stem()
                .map(|s| s.to_string_lossy().trim_start_matches('\0').to_string())
                .unwrap_or_default(),
        );
        // A stylesheet hashes as Vite names one (with its hash marker).
        let hash = if ext == "css" {
            crate::build::css_asset_hash(&String::from_utf8_lossy(bytes))
        } else {
            crate::build::content_hash(bytes)
        };
        // The file under the output directory, as the pattern renders it
        // (`assets/[name]-[hash][extname]` by default).
        let rendered = crate::build::render_asset_name(Some(pattern), &stem, &hash, &ext);
        fn base(file: &str) -> &str {
            file.rsplit('/').next().unwrap_or(file)
        }
        // A sheet a generateBundle hook replaced (`rename_sheet`), asked for
        // again by the same text: the Node server's bundle, served beside
        // the client's files, takes the replacement, the client's name for
        // it. A server with an output of its own emits the sheet as compiled,
        // as Vite's server environment emits its own copy: its hooks run on
        // its bundle and replace the sheet themselves (the StyleX plugin
        // appends its rules there too, and the name ends as the client's
        // when the rules do), and a sheet no hook touches stays as compiled.
        let renamed = if self.server {
            None
        } else {
            self.renamed.lock().unwrap().get(&rendered).cloned()
        };
        let (mine, bytes) = match &renamed {
            Some((file, source)) => (file.clone(), source.as_bytes()),
            None => (rendered, bytes),
        };
        // The same bytes written already under another name: that file
        // (see `by_source`), unless this name is the shorter, which the
        // emitter would have renamed the first to; it gets a file of its own.
        let file = {
            let mut by_source = self.by_source.lock().unwrap();
            let key = source_hash(bytes);
            let name = base(&mine);
            match by_source.get(&key) {
                Some(first) if (base(first).len(), base(first)) <= (name.len(), name) => {
                    first.clone()
                }
                _ => {
                    by_source.insert(key, mine.clone());
                    mine.clone()
                }
            }
        };
        // A sheet a hook re-emitted has no original file name (the hook
        // emits name and source alone), so its manifest row is keyed
        // `_<file>`, as the replacement's is on the client.
        let row_source = match &renamed {
            Some(_) => PathBuf::from(format!("_{}", base(&mine))),
            None => path.to_path_buf(),
        };
        self.asset_rows
            .lock()
            .unwrap()
            .push((row_source, file.clone()));
        if file == mine && self.written.lock().unwrap().insert(mine.clone()) {
            let dest = self.out_dir.join(&mine);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&dest, bytes).map_err(|e| format!("{}: {e}", dest.display()))?;
        }
        Ok(format!("{}{file}", self.base))
    }

    /// CSS a worker bundle's plugins routed through its `vite:css-post`:
    /// emitted beside the worker as Vite's worker build emits its chunk's
    /// sheet, minified under cssMinify, linked from nowhere.
    pub fn worker_css(&self, entry: &Path, css: &str) -> Result<String, String> {
        let path = entry.with_extension("css");
        let css = if self.minify {
            format!("{}\n", self.styles.minify(&path, css)?)
        } else {
            css.to_string()
        };
        self.write_as(&path, css.as_bytes(), &self.asset_pattern_sync())
    }

    /// Emits the file at `path`: a stylesheet compiled with its `url()`s
    /// emitted, anything else as its bytes.
    pub fn emit<'a>(
        &'a self,
        path: &'a Path,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let reentrant = self.emitting.lock().unwrap().contains(path);
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("css"))
                && !reentrant
            {
                let css = std::fs::read_to_string(path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                return self.css_asset(path, css, None).await;
            }
            let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            // vite:asset emits the file with its root-relative path as
            // `originalFileName` and its base name as `name`.
            self.write(path, &bytes, self.root_relative(path)).await
        })
    }

    /// An asset imported by `id` (its query included) or named by a CSS
    /// `url()`: its data URL when Vite's build would inline it
    /// (`fileToBuiltUrl` → `shouldInline`: never with `?no-inline`, always
    /// with `?inline`, never an `.html` or an svg with a fragment, else under
    /// the client's `build.assetsInlineLimit` unless a Git LFS pointer), else
    /// emitted as [`Emitter::emit`] emits it. An svg inlines as
    /// `data:image/svg+xml,…` (svgToDataURL), anything else base64.
    pub async fn asset_url(&self, path: &Path, id: &str) -> Result<String, String> {
        let is_svg = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
        let inline = if oj_server::has_word_param(id, "no-inline") {
            false
        } else if oj_server::has_word_param(id, "inline") {
            true
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("html"))
            || (is_svg && id.contains('#'))
        {
            false
        } else {
            let limit = self.styles.inline_limit();
            std::fs::metadata(path).is_ok_and(|m| m.len() < limit)
        };
        if inline {
            let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            if !bytes.starts_with(b"version https://git-lfs.github.com") {
                return Ok(if is_svg {
                    oj_server::svg_to_data_url(&bytes)
                } else {
                    oj_server::asset_data_url(path, &bytes)
                });
            }
        }
        let url = self.emit(path).await?;
        self.note_module_asset(id, &url);
        Ok(url)
    }

    /// Records `url` (a written file's, not a data URL) as an asset of the
    /// module `id`.
    pub fn note_module_asset(&self, id: &str, url: &str) {
        if url.starts_with("data:") {
            return;
        }
        let file = self.file_of(url);
        let mut assets = self.module_assets.lock().unwrap();
        let files = assets.entry(id.to_string()).or_default();
        if !files.contains(&file) {
            files.push(file);
        }
    }

    /// A stylesheet's text emitted as the file at `path` (a CSS module's
    /// scoped sheet is not the file's bytes): Tailwind when it uses it, the
    /// "normal" plugin transforms of `slots`, its `url()`s emitted, minified
    /// under the client's cssMinify (ending in a newline, as Vite's
    /// finalizeCss), then hashed and recorded.
    pub async fn css(
        &self,
        path: &Path,
        css: String,
        slots: Option<oj_server::StyleSlots<'_>>,
    ) -> Result<String, String> {
        self.sheet(path, css, slots, true, None).await
    }

    /// [`Emitter::css`] for a `?url` import: the same file, which the page
    /// does not link (Vite emits it as an asset, apart from the chunk's CSS).
    pub async fn css_asset(
        &self,
        path: &Path,
        css: String,
        slots: Option<oj_server::StyleSlots<'_>>,
    ) -> Result<String, String> {
        self.sheet(path, css, slots, false, None).await
    }

    /// [`Emitter::css_asset`] for the `?url` module `id`: the sheet's own
    /// `url()` files are its assets too (css-post adds them to the chunk's
    /// `importedAssets` as it resolves the sheet's urls, before the sheet).
    pub async fn css_asset_of(
        &self,
        path: &Path,
        css: String,
        slots: Option<oj_server::StyleSlots<'_>>,
        id: &str,
    ) -> Result<String, String> {
        self.sheet(path, css, slots, false, Some(id)).await
    }

    async fn sheet(
        &self,
        path: &Path,
        css: String,
        slots: Option<oj_server::StyleSlots<'_>>,
        link: bool,
        owner: Option<&str>,
    ) -> Result<String, String> {
        self.emitting.lock().unwrap().insert(path.to_path_buf());
        let result = async {
            // Plain `@import`s are inlined ahead of the PostCSS chain (a
            // `?url` sheet of fonts importing a package's `@font-face`
            // sheet once shipped the bare `@import` itself).
            let css = self.styles.tailwind(path, css).await?;
            let css = oj_server::style_slot(slots, css, "normal").await?;
            // A linked sheet's `url()` files are its module's assets; a
            // `?url` sheet's are its `?url` module's, when the caller names it.
            let owner = if link {
                Some(path.to_string_lossy().into_owned())
            } else {
                owner.map(str::to_string)
            };
            let css = self
                .rewrite_urls(&css, path.parent().unwrap_or(path), owner.as_deref())
                .await?;
            // A `?url` sheet is an asset of its own, finished here; a linked
            // sheet joins its chunk's, which renderChunk finishes whole
            // (Vite's finalizeCss over the concatenation: one minify, the
            // at-rules hoisted), so it waits as compiled.
            let css = if self.minify && !link {
                format!("{}\n", self.styles.minify(path, &css)?)
            } else {
                css
            };
            if !link {
                // A compiled .scss/.less sheet ships as .css, named as
                // css-post emits a `?url` sheet: `originalFileName` the
                // sheet's own path (`cleanUrl(id)`, absolute, as the
                // app's `assetFileNames` and the hooks' bundle see it).
                let original = path.to_string_lossy().replace('\\', "/");
                let url = self
                    .write(
                        &path.with_extension("css"),
                        css.as_bytes(),
                        Some(original.clone()),
                    )
                    .await?;
                self.url_sheet_origins
                    .lock()
                    .unwrap()
                    .insert(self.file_of(&url), original);
                let mut emitted = self.emitted_css.lock().unwrap();
                if !emitted.contains(&url) {
                    emitted.push(url.clone());
                }
                drop(emitted);
                if let Some(id) = owner {
                    self.url_sheets
                        .lock()
                        .unwrap()
                        .push((id.to_string(), url.clone()));
                }
                return Ok(url);
            }
            // A linked sheet waits for its chunk: renderChunk writes the
            // chunk's one sheet (`chunk_sheet`), named after the chunk.
            self.module_css
                .lock()
                .unwrap()
                .insert(path.to_path_buf(), css);
            Ok(String::new())
        }
        .await;
        self.emitting.lock().unwrap().remove(path);
        result
    }

    /// CSS a plugin routed through the client's `vite:css-post` for module
    /// `id` (UnoCSS's generated layers): it takes the place of the sheet
    /// emitted for that module, as vite:css-post keeps one per module, and is
    /// minified and named like any client sheet. CSS for no emitted sheet is
    /// linked as a sheet of its own.
    pub fn plugin_css(&self, id: &str, css: &str) -> Result<(), String> {
        let path = match id.split(['?', '#']).next().unwrap_or(id) {
            "" => self.assets_dir.join("plugin.css"),
            clean => PathBuf::from(clean),
        };
        // The module's chunk sheet, rewritten with the plugin's CSS in the
        // module's place; the file keeps the name it was hashed and linked
        // under, as Vite's asset keeps its name when a plugin's generateBundle
        // rewrites its source.
        let holder = {
            let sheets = self.chunk_sheets.lock().unwrap();
            sheets
                .values()
                .find(|s| s.modules.contains(&path))
                .map(|s| (s.chunk.clone(), s.file.clone(), s.modules.clone()))
        };
        if let Some((chunk, file, modules)) = holder {
            let joined: String = {
                let mut module_css = self.module_css.lock().unwrap();
                module_css.insert(path, css.to_string());
                modules
                    .iter()
                    .filter_map(|m| module_css.get(m))
                    .cloned()
                    .collect()
            };
            let joined = self.finalize_sheet(&chunk, joined)?;
            let dest = self
                .assets_dir
                .parent()
                .unwrap_or(&self.assets_dir)
                .join(&file);
            return std::fs::write(&dest, joined).map_err(|e| format!("{}: {e}", dest.display()));
        }
        let css = if self.minify {
            format!("{}\n", self.styles.minify(&path, css)?)
        } else {
            css.to_string()
        };
        let url = self.write_as(
            &path.with_extension("css"),
            css.as_bytes(),
            &self.asset_pattern_sync(),
        )?;
        let old = self.standalone.lock().unwrap().insert(path, url.clone());
        let mut urls = self.css_urls.lock().unwrap();
        match old.and_then(|old| urls.iter().position(|u| *u == old).map(|i| (i, old))) {
            Some((i, old)) if old != url => {
                urls[i] = url;
                // Nothing else links the placeholder sheet.
                let _ = std::fs::remove_file(self.out_dir.join(self.file_of(&old)));
            }
            Some(_) => {}
            None if !urls.contains(&url) => urls.push(url),
            None => {}
        }
        Ok(())
    }

    /// A plugin's late CSS (the StyleX sheet, complete only once every module
    /// compiled) appended to the first stylesheet the client emitted, as the
    /// plugin's generateBundle does (`current + '\n' + css`): the file keeps
    /// the name it was hashed and linked under. With no stylesheet it is the
    /// plugin's writeBundle fallback, `assets/<name>`, linked from nowhere.
    #[cfg(test)]
    pub fn append_generated_css(&self, name: &str, css: &str) -> Result<(), String> {
        let names = self.css_file_names();
        let picked = oj_stylex::plugin::pick_css_asset(&names).map(|at| names[at].clone());
        self.append_generated_css_to(picked, name, css)
    }

    /// Every stylesheet the client emitted, by file name under the out dir
    /// (the chunks' sheets, the `?url` ones, a plugin's own), sorted: what
    /// the StyleX plugin's generateBundle picks its target from.
    pub fn css_file_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .chunk_sheets
            .lock()
            .unwrap()
            .values()
            .map(|s| s.file.clone())
            .collect();
        for url in self.emitted_css.lock().unwrap().iter() {
            names.push(self.file_of(url));
        }
        for url in self.standalone.lock().unwrap().values() {
            names.push(self.file_of(url));
        }
        names.sort();
        names
    }

    /// [`Emitter::append_generated_css`] onto `picked` (a name from
    /// [`Emitter::css_file_names`]); the plugin's default pick is the first
    /// `index-<hash>.css` (the entry's), else the first `style-<hash>.css`,
    /// else the first sheet, and its `cssInjectionTarget` chooses before it.
    pub fn append_generated_css_to(
        &self,
        picked: Option<String>,
        name: &str,
        css: &str,
    ) -> Result<(), String> {
        let out_dir = self.out_dir.as_path();
        let file = match picked {
            Some(file) => out_dir.join(file),
            None => {
                std::fs::create_dir_all(&self.assets_dir).map_err(|e| e.to_string())?;
                return std::fs::write(self.assets_dir.join(name), css).map_err(|e| e.to_string());
            }
        };
        let current =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let joined = if current.is_empty() {
            css.to_string()
        } else {
            format!("{current}\n{css}")
        };
        std::fs::write(&file, joined).map_err(|e| format!("{}: {e}", file.display()))
    }

    /// A `?inline` sheet's text: compiled and its `url()`s emitted as `css`
    /// does, but returned, minified under the importing environment's
    /// cssMinify with no trailing newline.
    pub async fn inline_css(
        &self,
        path: &Path,
        css: String,
        server: bool,
        slots: Option<oj_server::StyleSlots<'_>>,
    ) -> Result<String, String> {
        let css = self.styles.tailwind(path, css).await?;
        let css = oj_server::style_slot(slots, css, "normal").await?;
        let css = self
            .rewrite_urls(&css, path.parent().unwrap_or(path), None)
            .await?;
        let minify = if server {
            self.styles.minify_ssr
        } else {
            self.styles.minify_client
        };
        if minify {
            self.styles.minify(path, &css)
        } else {
            Ok(css)
        }
    }

    /// Every relative `url(...)` of a sheet in `dir` emitted and pointed at
    /// its URL; `data:`, `http(s):`, `//`, `#` and root-absolute ones, and
    /// missing files, stay as written. A file emitted is an asset of the
    /// module `owner` (a linked sheet's), as vite:css-post adds a chunk
    /// sheet's url() files to the chunk's `importedAssets`, which the
    /// manifest lists under `assets`.
    async fn rewrite_urls(
        &self,
        css: &str,
        dir: &Path,
        owner: Option<&str>,
    ) -> Result<String, String> {
        let mut out = String::with_capacity(css.len());
        let mut last = 0;
        for site in css_urls(css) {
            out.push_str(&css[last..site.start]);
            last = site.end;
            let target = site.url.trim();
            let keep = target.starts_with("data:")
                || target.starts_with("http:")
                || target.starts_with("https:")
                || target.starts_with("//")
                || target.starts_with('#')
                || target.starts_with('/');
            let clean = target.split(['?', '#']).next().unwrap_or(target);
            let abs = dir.join(clean);
            if keep || !abs.is_file() {
                out.push_str(&css[site.start..site.end]);
                continue;
            }
            let suffix = &target[clean.len()..];
            let url = self.asset_url(&normalize(&abs), target).await?;
            if let Some(owner) = owner {
                self.note_module_asset(owner, &url);
            }
            out.push_str(&format!(
                "url({})",
                serde_json::Value::String(format!("{url}{suffix}"))
            ));
        }
        out.push_str(&css[last..]);
        Ok(out)
    }

    /// `chain` (the workers whose bundles import `path`, empty from the
    /// client or server) with `path` last; a worker importing itself through
    /// them fails, as in Vite, before it could wait on its own bundle.
    fn worker_chain(&self, path: &Path, chain: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
        let mut new_chain = chain.to_vec();
        new_chain.push(path.to_path_buf());
        if !chain.iter().any(|p| p == path) {
            return Ok(new_chain);
        }
        let root = self.styles.root();
        let names: Vec<String> = new_chain
            .iter()
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        Err(format!(
            "Circular worker imports detected. Vite does not support it. Import chain: {}",
            names.join(" -> ")
        ))
    }

    /// A worker entry's bundle under `chain`: a finished one is reused, as
    /// Vite's worker output cache is.
    pub async fn worker_code(
        &self,
        path: &Path,
        chain: &[PathBuf],
    ) -> Result<WorkerBundle, String> {
        let new_chain = self.worker_chain(path, chain)?;
        if let Some(done) = self.worker_codes.lock().unwrap().get(path) {
            return Ok(done.clone());
        }
        let cell = Arc::clone(
            self.worker_bundling
                .lock()
                .unwrap()
                .entry((path.to_path_buf(), chain.to_vec()))
                .or_default(),
        );
        let bundler = self.worker_bundler.lock().unwrap().clone();
        let result = cell
            .get_or_try_init(|| async move {
                let bundler = bundler
                    .ok_or_else(|| format!("oj: no worker bundler for {}", path.display()))?;
                bundler(path.to_path_buf(), new_chain).await
            })
            .await
            .cloned();
        if let Ok(done) = &result {
            let mut codes = self.worker_codes.lock().unwrap();
            if !codes.contains_key(path) {
                codes.insert(path.to_path_buf(), done.clone());
                self.worker_order.lock().unwrap().push(path.to_path_buf());
            }
        }
        if let Err(e) = &result {
            self.worker_error
                .lock()
                .unwrap()
                .get_or_insert_with(|| e.clone());
        }
        result
    }

    /// The emitted URL of a worker entry's bundle.
    pub async fn worker(&self, path: &Path, chain: &[PathBuf]) -> Result<String, String> {
        let bundle = self.worker_code(path, chain).await?;
        if self
            .worker_files
            .lock()
            .unwrap()
            .insert(bundle.file_name.clone())
        {
            let assets = self.out_dir.as_path();
            let dest = assets.join(&bundle.file_name);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&dest, bundle.code.as_bytes()).map_err(|e| e.to_string())?;
        }
        Ok(format!("{}{}", self.base, bundle.file_name))
    }

    /// The client's worker bundles the modules `module_ids` reference,
    /// written under this emitter's output too, as Vite's worker plugin
    /// emits them in every environment whose bundle keeps a referencing
    /// module live (the worker output cache is the config's, shared by the
    /// environments; the asset plugin then drops them where
    /// `build.emitAssets` is off). A worker a live worker references comes
    /// along. Each bundle's entry, the files beside it, its module assets
    /// and its sheets are copied once and listed among this emitter's worker
    /// files, so the bundle's hooks and its manifest see them. The files
    /// written, sorted.
    pub fn adopt_live_workers(
        &self,
        client: &Emitter,
        module_ids: &[&str],
    ) -> std::io::Result<Vec<String>> {
        let mut written = Vec::new();
        for bundle in client.live_worker_bundles(module_ids) {
            let files = std::iter::once(&bundle.file_name)
                .chain(&bundle.files)
                .chain(&bundle.assets)
                .chain(&bundle.css);
            for file in files {
                let from = client.out_dir.join(file);
                let to = self.out_dir.join(file);
                if from == to || !from.is_file() {
                    continue;
                }
                if !self.worker_files.lock().unwrap().insert(file.clone()) {
                    continue;
                }
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&from, &to)?;
                written.push(file.clone());
            }
        }
        written.sort();
        Ok(written)
    }

    /// The finished worker bundles a bundle over the modules `module_ids`
    /// keeps live, in the order they finished: those a module's URL names
    /// (Vite's worker cache: a reference is kept by the module that holds
    /// it), and the workers those reference in turn (a nested worker's URL
    /// is among its parent's module assets), each once. What a bundle's
    /// output carries of the cache and what its manifest's `_worker_` rows
    /// list (`getLiveAssetFileNames`, `getChunkManifest`).
    pub fn live_worker_bundles(&self, module_ids: &[&str]) -> Vec<WorkerBundle> {
        let referenced: std::collections::HashSet<String> = self
            .assets_of_modules(module_ids.iter().copied())
            .into_iter()
            .collect();
        let bundles: Vec<WorkerBundle> = {
            let codes = self.worker_codes.lock().unwrap();
            self.worker_order
                .lock()
                .unwrap()
                .iter()
                .filter_map(|entry| codes.get(entry).cloned())
                .collect()
        };
        let mut live: std::collections::HashSet<String> = referenced;
        loop {
            let more: Vec<String> = bundles
                .iter()
                .filter(|b| live.contains(&b.file_name))
                .flat_map(|b| b.assets.iter().cloned())
                .filter(|file| !live.contains(file))
                .collect();
            if more.is_empty() {
                break;
            }
            live.extend(more);
        }
        bundles
            .into_iter()
            .filter(|b| live.contains(&b.file_name))
            .collect()
    }
}

/// A `url(...)` in a stylesheet: the whole span and the URL inside (quotes
/// stripped), Vite's `url\(\s*(['"]?)([^'")]+)\1\s*\)`.
struct CssUrl<'a> {
    start: usize,
    end: usize,
    url: &'a str,
}

fn css_urls(css: &str) -> Vec<CssUrl<'_>> {
    let mut out = Vec::new();
    let b = css.as_bytes();
    let mut from = 0;
    while let Some(i) = css[from..].find("url(") {
        let start = from + i;
        from = start + 4;
        let mut j = from;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let quote = match b.get(j) {
            Some(q @ (b'\'' | b'"')) => {
                j += 1;
                Some(*q)
            }
            _ => None,
        };
        let url_start = j;
        while j < b.len() && !matches!(b[j], b'\'' | b'"' | b')') {
            j += 1;
        }
        if j == url_start || j >= b.len() {
            continue;
        }
        let url_end = j;
        match quote {
            Some(q) if b[j] == q => j += 1,
            Some(_) => continue,
            None if b[j] != b')' => continue,
            None => {}
        }
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if b.get(j) != Some(&b')') {
            continue;
        }
        out.push(CssUrl {
            start,
            end: j + 1,
            url: &css[url_start..url_end],
        });
        from = j + 1;
    }
    out
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// A file as a `data:` URI (`?inline` of a non-stylesheet), Vite's
/// `assetToDataURL`: an SVG as `svgToDataURL` writes it, any other file
/// base64.
fn data_uri(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(oj_server::asset_data_url(path, &bytes))
}

/// The options a worker wrapper starts its worker with: a module only when
/// `worker.format` is "es" (Vite's worker load; unbundled dev always serves
/// modules).
pub(crate) fn worker_type_option(module: bool) -> &'static str {
    if module {
        "{ type: \"module\", name: options?.name }"
    } else {
        "{ name: options?.name }"
    }
}

/// Vite's `?worker&inline` in a bundled environment: the bundled worker in
/// the importer as a string, started from a Blob URL that revokes itself
/// (through `self.location` in a classic worker), falling back to a data:
/// URL; a SharedWorker always takes the data: URL (a blob URL would make
/// separate instances).
pub(crate) fn inline_worker_module(shared: bool, code: &str, module: bool) -> String {
    let js_content = format!(
        "const jsContent = {};",
        serde_json::Value::String(code.to_string())
    );
    let options = worker_type_option(module);
    let revoke = if module {
        "'URL.revokeObjectURL(import.meta.url);'"
    } else {
        "'(self.URL || self.webkitURL).revokeObjectURL(self.location.href);'"
    };
    if !shared {
        return format!(
            r#"{js_content}
const blob = typeof self !== "undefined" && self.Blob && new Blob([{revoke}, jsContent], {{ type: "text/javascript;charset=utf-8" }});
export default function WorkerWrapper(options) {{
  let objURL;
  try {{
    objURL = blob && (self.URL || self.webkitURL).createObjectURL(blob);
    if (!objURL) throw '';
    const worker = new Worker(objURL, {options});
    worker.addEventListener("error", () => {{
      (self.URL || self.webkitURL).revokeObjectURL(objURL);
    }});
    return worker;
  }} catch (e) {{
    return new Worker('data:text/javascript;charset=utf-8,' + encodeURIComponent(jsContent), {options});
  }}
}}
"#
        );
    }
    format!(
        r#"{js_content}
export default function WorkerWrapper(options) {{
  return new SharedWorker('data:text/javascript;charset=utf-8,' + encodeURIComponent(jsContent), {options});
}}
"#
    )
}

/// The dev bundle's cache keys for compiled sheets: a long-lived dev engine
/// caches modules by id, so a sheet a style input feeds (a partial, the
/// Tailwind config) must restart it (`compiled_sheets` says whether any
/// sheet was compiled at all).
#[derive(Default)]
pub(crate) struct DevStyleState {
    pub compiled_sheets: std::sync::atomic::AtomicBool,
}

/// A dev client bundle's linked stylesheets, each with the module that
/// linked it, in the order their loads finished.
#[derive(Default)]
pub(crate) struct LinkedSheets(Vec<(String, String)>);

impl LinkedSheets {
    fn link(&mut self, id: &str, href: String) {
        if !self.0.iter().any(|(_, h)| *h == href) {
            self.0.push((id.to_string(), href));
        }
    }

    /// The links in the order they were made.
    pub fn urls(&self) -> Vec<String> {
        self.0.iter().map(|(_, h)| h.clone()).collect()
    }

    /// The links in the bundle's execution order, as Vite's dev client
    /// injects sheets when their modules run; one no chunk holds goes last.
    pub fn in_bundle_order(&self, outputs: &[rolldown_common::Output]) -> Vec<String> {
        let order = module_order(outputs);
        let mut links: Vec<&(String, String)> = self.0.iter().collect();
        links.sort_by_key(|(id, _)| order.get(id.as_str()).copied().unwrap_or(usize::MAX));
        links.into_iter().map(|(_, h)| h.clone()).collect()
    }
}

/// Each module's place in a bundle's execution order, as Vite's
/// getCssFilesForChunk walks a chunk's sheets: the chunks a chunk imports
/// run before it, depth first from the entries, then the dynamic chunks in
/// the order they are imported; a chunk nothing reaches goes last. A chunk
/// lists its own modules in execution order. Keyed by id and by its path.
fn module_order(outputs: &[rolldown_common::Output]) -> HashMap<&str, usize> {
    use rolldown_common::OutputChunk;
    fn visit<'a>(
        chunk: &'a OutputChunk,
        by_name: &HashMap<&str, &'a OutputChunk>,
        seen: &mut std::collections::HashSet<&'a str>,
        ordered: &mut Vec<&'a OutputChunk>,
    ) {
        if !seen.insert(chunk.filename.as_str()) {
            return;
        }
        for name in &chunk.imports {
            if let Some(imported) = by_name.get(name.as_str()) {
                visit(imported, by_name, seen, ordered);
            }
        }
        ordered.push(chunk);
    }
    let chunks: Vec<&OutputChunk> = outputs
        .iter()
        .filter_map(|o| match o {
            rolldown_common::Output::Chunk(c) => Some(&**c),
            rolldown_common::Output::Asset(_) => None,
        })
        .collect();
    let by_name: HashMap<&str, &OutputChunk> =
        chunks.iter().map(|c| (c.filename.as_str(), *c)).collect();
    let (mut seen, mut ordered) = (Default::default(), Vec::new());
    for entry in chunks.iter().filter(|c| c.is_entry) {
        visit(entry, &by_name, &mut seen, &mut ordered);
    }
    let mut next = 0;
    while let Some(chunk) = ordered.get(next).copied() {
        next += 1;
        for name in &chunk.dynamic_imports {
            if let Some(imported) = by_name.get(name.as_str()) {
                visit(imported, &by_name, &mut seen, &mut ordered);
            }
        }
    }
    for chunk in &chunks {
        visit(chunk, &by_name, &mut seen, &mut ordered);
    }
    let mut order = HashMap::new();
    for (i, id) in ordered.iter().flat_map(|c| c.module_ids.iter()).enumerate() {
        let id = id.as_str();
        order.entry(id).or_insert(i);
        order
            .entry(id.split(['?', '#']).next().unwrap_or(id))
            .or_insert(i);
    }
    order
}

/// Where the asset modules point.
pub(crate) enum AssetMode {
    /// The dev server's files: `/@oj-start/fs/<abs>`, workers on the dev
    /// pipeline. `css_urls` collects the linked stylesheets.
    Dev {
        css_urls: Arc<Mutex<LinkedSheets>>,
        state: Arc<DevStyleState>,
        /// The dev urls' prefix under `base`.
        url_base: String,
    },
    /// The build's emitter; `server` for the server bundle (which links no
    /// stylesheet and minifies `?inline` sheets under ssr's cssMinify).
    /// `worker_chain` is a worker bundle's chain (empty for the client and
    /// server), the workers it imports bundling under it.
    Build {
        emitter: Arc<Emitter>,
        server: bool,
        worker_chain: Vec<PathBuf>,
    },
}

pub(crate) const DEV_FS_BASE: &str = "/@oj-start/fs";

/// The client's numeric `build.assetsInlineLimit` (its environment's own
/// first; Vite's default 4096), the limit Vite's `shouldInline` reads.
pub(crate) fn client_inline_limit(config: &oj_config::OjConfig) -> u64 {
    config
        .build
        .as_ref()
        .and_then(|b| {
            b.assets_inline_limit_envs
                .as_ref()
                .and_then(|envs| envs.get("client")?.as_u64())
                .or(b.assets_inline_limit)
        })
        .unwrap_or(4096)
}

/// Vite's `fileToDevUrl` for an `.svg`, the one type dev inlines on its own:
/// "if is svg and it's inlined in build, also inline it in dev to match the
/// behaviour in build due to quote handling differences". The data URL when
/// the build's `shouldInline` would say so (no `no-inline` on the id, no
/// `#` fragment, the file under `assetsInlineLimit`, not a Git LFS
/// placeholder); `None` for anything else, which stays the served url. `id`
/// is the import as written (with its query), `path` the file it names.
pub(crate) fn dev_svg_inline(path: &Path, id: &str, inline_limit: u64) -> Option<String> {
    if !ext_of(&path.to_string_lossy()).eq_ignore_ascii_case("svg") {
        return None;
    }
    let query = id.split_once('?').map_or("", |(_, q)| q);
    if has_no_inline(query) || id.contains('#') {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    const GIT_LFS_PREFIX: &[u8] = b"version https://git-lfs.github.com";
    if (bytes.len() as u64) >= inline_limit || bytes.starts_with(GIT_LFS_PREFIX) {
        return None;
    }
    Some(oj_server::svg_to_data_url(&bytes))
}

/// Where the dev server serves a stylesheet a plugin serves with no file
/// behind it: its id in Vite's `/@id/` spelling (`\0` as `__x00__`).
pub(crate) const DEV_ID_BASE: &str = "/@oj-start/id/";

pub(crate) fn dev_id_url(url_base: &str, id: &str) -> String {
    let mut out = format!("{url_base}{DEV_ID_BASE}");
    for c in id.replace('\0', "__x00__").chars() {
        match c {
            '%' | '?' | '#' | ' ' | '"' | '<' | '>' => out.push_str(&format!("%{:02X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The id a [`dev_id_url`] names, from the part after [`DEV_ID_BASE`]
/// (percent-decoded already).
pub(crate) fn id_of_dev_url(rest: &str) -> String {
    rest.replace("__x00__", "\0")
}

pub(crate) struct StartAssetsPlugin {
    root: PathBuf,
    styles: Arc<Styles>,
    mode: AssetMode,
    /// The app's `public` directory, whose files an import by root-absolute
    /// URL (`/robots.txt?url`, `/logo.png`) names, as vite:asset serves
    /// them: never bundled, their URL under the base.
    public_dir: Option<PathBuf>,
    /// The bundle's plugin host, whose "pre" and "normal" transforms a
    /// stylesheet runs through as it compiles ("post" ones run on the module
    /// this loads, as rolldown transforms it).
    plugins: Option<Arc<oj_server::plugins::PluginHost>>,
    /// The client's `build.manifest` file (see [`Self::emitting_manifest`]).
    manifest: Option<String>,
}

impl std::fmt::Debug for StartAssetsPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StartAssetsPlugin")
    }
}

impl StartAssetsPlugin {
    pub fn new(root: &Path, styles: Arc<Styles>, mode: AssetMode) -> Self {
        Self {
            root: root.to_path_buf(),
            styles,
            mode,
            public_dir: None,
            plugins: None,
            manifest: None,
        }
    }

    /// The bundle writes its `build.manifest` file (`.vite/manifest.json`)
    /// as Vite's vite:manifest plugin emits it: an asset added to the bundle
    /// in generateBundle, after the app's hooks (a post plugin renaming an
    /// asset is in it) and after the pure CSS chunks went (their sheets are
    /// its asset rows, as css-post leaves them), so rolldown writes it with
    /// the bundle and a writeBundle hook listing the output directory finds
    /// it there.
    pub fn emitting_manifest(mut self, name: Option<String>) -> Self {
        self.manifest = name;
        self
    }

    pub fn with_plugins(mut self, host: Option<Arc<oj_server::plugins::PluginHost>>) -> Self {
        self.plugins = host;
        self
    }

    pub fn with_public_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.public_dir = dir;
        self
    }

    /// vite:asset's checkPublicFile for a root-absolute import: a file under
    /// `public` that no file under the root answers, imported as an asset
    /// (`?url`, an asset extension, `assetsInclude`), is its own module.
    fn public_asset_id(&self, spec: &str) -> Option<String> {
        let public_dir = self.public_dir.as_ref()?;
        let rest = spec.strip_prefix('/')?;
        if rest.starts_with('/') {
            return None;
        }
        let (path, query) = match rest.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (rest, None),
        };
        if path.is_empty() {
            return None;
        }
        let under_root = self.root.join(path);
        if under_root.exists() {
            return None;
        }
        let params = || query.unwrap_or("").split('&');
        if params().any(|p| p == "worker" || p == "sharedworker") {
            return None;
        }
        let asset = params().any(|p| p == "url")
            || Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(oj_compiler::assets::is_asset_ext)
            || oj_compiler::assets::is_included_asset(&self.root, &under_root.to_string_lossy());
        if !asset || crate::build::public_file(public_dir, path).is_none() {
            return None;
        }
        Some(match query {
            Some(q) => format!("{}{path}?{q}", crate::build::PUBLIC_FILE_ID),
            None => format!("{}{path}", crate::build::PUBLIC_FILE_ID),
        })
    }

    async fn url_for(&self, path: &Path) -> Result<String, String> {
        match &self.mode {
            AssetMode::Dev { url_base, .. } => {
                Ok(format!("{url_base}{DEV_FS_BASE}{}", path.display()))
            }
            AssetMode::Build { emitter, .. } => emitter.emit(path).await,
        }
    }

    /// An asset import's value: in dev, a small `.svg` is its data URL as
    /// Vite's `fileToDevUrl` inlines it ([`dev_svg_inline`]), anything else
    /// its served url; the build's emitter inlines or emits by the same rule.
    async fn asset_url_for(&self, path: &Path, id: &str) -> Result<String, String> {
        match &self.mode {
            AssetMode::Dev { .. } => {
                if let Some(data) = dev_svg_inline(path, id, self.styles.inline_limit()) {
                    return Ok(data);
                }
                self.url_for(path).await
            }
            AssetMode::Build { emitter, .. } => emitter.asset_url(path, id).await,
        }
    }

    /// A worker's URL: the dev pipeline's (root-relative, `/@fs` outside the
    /// root) with Vite's `worker_file&type=<worker_type>`, which that pipeline
    /// serves with the env prelude, or the build's emitted bundle.
    async fn worker_url_for(&self, path: &Path, worker_type: &str) -> Result<String, String> {
        match &self.mode {
            AssetMode::Dev { url_base, .. } => Ok(match path.strip_prefix(&self.root) {
                Ok(rel) => format!(
                    "{url_base}/{}?worker_file&type={worker_type}",
                    rel.to_string_lossy().replace('\\', "/")
                ),
                Err(_) => format!(
                    "{url_base}/@fs{}?worker_file&type={worker_type}",
                    path.display()
                ),
            }),
            AssetMode::Build {
                emitter,
                worker_chain,
                ..
            } => emitter.worker(path, worker_chain).await,
        }
    }

    async fn module(&self, id: &str, path: &Path) -> Result<Option<String>, String> {
        let json = |s: &str| serde_json::Value::String(s.to_string()).to_string();
        let dev = matches!(self.mode, AssetMode::Dev { .. });
        // A plugin-served sheet's `\0` id takes the tag of what it names.
        let Some(tag) = asset_tag(&self.root, id.trim_start_matches('\0'), dev) else {
            // A bare `.svg` (or `?react` one) no plugin componentized: its
            // URL, or its data URL when small (Vite's dev inlines an svg the
            // build would).
            // Without a trailing semicolon, as Vite's asset plugin writes an
            // asset module (a chunk's map shows the text in sourcesContent).
            if path.extension().is_some_and(|e| e == "svg") {
                return Ok(Some(format!(
                    "export default {}",
                    json(&self.asset_url_for(path, id).await?)
                )));
            }
            return Ok(None);
        };
        let path_str = path.to_string_lossy();
        let slots = self
            .plugins
            .as_deref()
            .map(|host| oj_server::StyleSlots { host, id });
        Ok(Some(match tag {
            AssetTag::Raw => {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                format!("export default {}", json(&text))
            }
            // Vite's vite:css takes a built `?url` sheet as `?transform-only`:
            // compiled through the plugins under that id and emitted like a
            // linked sheet, its module importing that id for the "post" ones.
            AssetTag::Url if is_style_path(&path_str) && !dev => {
                let AssetMode::Build { emitter, .. } = &self.mode else {
                    unreachable!("a build mode")
                };
                let only = format!("{}?transform-only", path.display());
                let slots = self
                    .plugins
                    .as_deref()
                    .map(|host| oj_server::StyleSlots { host, id: &only });
                let source = oj_server::read_style_source(slots, path).await?;
                let source = oj_server::style_slot(slots, source, "pre").await?;
                let css = if is_css_module(&path_str) || !path_str.ends_with(".css") {
                    self.styles.compile(path, source).await?.css
                } else {
                    source
                };
                let url = emitter.css_asset_of(path, css, slots, id).await?;
                // The sheet is an asset of this module's chunk (css-post's
                // renderChunk adds it to `importedAssets` of the chunk that
                // holds the `?url` module), listed on its manifest row.
                emitter.note_module_asset(id, &url);
                // One line, as vite:css writes the module (its map then
                // places the export where Vite's does).
                format!("import {};export default {}", json(&only), json(&url))
            }
            AssetTag::Url => format!(
                "export default {}",
                json(&self.asset_url_for(path, id).await?)
            ),
            // Vite's wasm plugin's `?init` module, text for text: `initWasm`
            // from the helper over the file's URL (a data URL under the
            // limit, else the emitted file's).
            AssetTag::WasmInit => format!(
                "\n  import {{ initWasm }} from \"{}\"\n  export default opts => initWasm({}, opts)\n  ",
                crate::build::WASM_HELPER_ID,
                json(&self.asset_url_for(path, id).await?)
            ),
            AssetTag::Inline if is_style_path(&path_str) => match &self.mode {
                AssetMode::Dev { state, .. } => {
                    state
                        .compiled_sheets
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.styles.dev_inline(path, slots).await?
                }
                AssetMode::Build {
                    emitter, server, ..
                } => {
                    let source = oj_server::read_style_source(slots, path).await?;
                    let source = oj_server::style_slot(slots, source, "pre").await?;
                    let compiled = self.styles.compile(path, source).await?;
                    // A build gives a CSS module's class map even inlined.
                    if is_css_module(&path_str) {
                        oj_server::style_slot(slots, compiled.css, "normal").await?;
                        compiled.code
                    } else {
                        let css = emitter
                            .inline_css(path, compiled.css, *server, slots)
                            .await?;
                        format!("export default {}", json(&css))
                    }
                }
            },
            AssetTag::Inline => format!("export default {}", json(&data_uri(path)?)),
            AssetTag::Worker { shared, form } => {
                let ctor = if shared { "SharedWorker" } else { "Worker" };
                let module = match &self.mode {
                    AssetMode::Dev { .. } => true,
                    AssetMode::Build { emitter, .. } => emitter.worker_is_module(),
                };
                // Vite's vite:worker: a worker importing its own entry starts
                // itself again, at its own URL.
                let own = matches!(
                    &self.mode,
                    AssetMode::Build { worker_chain, .. } if worker_chain.last().is_some_and(|p| p == path)
                );
                match (form, &self.mode) {
                    (
                        WorkerForm::Inline,
                        AssetMode::Build {
                            emitter,
                            worker_chain,
                            ..
                        },
                    ) if !own => inline_worker_module(
                        shared,
                        &emitter.worker_code(path, worker_chain).await?.code,
                        module,
                    ),
                    _ => {
                        // `module`, as Vite's dev worker load names every
                        // `?worker` import, unless oj's rewrite of
                        // `new Worker(new URL(...), opts)` passed the options' type.
                        let worker_type = match form {
                            WorkerForm::Url => id
                                .split_once('?')
                                .map_or("", |(_, q)| q)
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("worker_type="))
                                .filter(|t| matches!(*t, "classic" | "ignore"))
                                .unwrap_or("module"),
                            _ => "module",
                        };
                        let url = if own {
                            "self.location.href".to_string()
                        } else {
                            let worker_url = self.worker_url_for(path, worker_type).await?;
                            if let AssetMode::Build { emitter, .. } = &self.mode {
                                emitter.note_module_asset(id, &worker_url);
                            }
                            json(&worker_url)
                        };
                        if matches!(form, WorkerForm::Url) {
                            format!("export default {url};")
                        } else {
                            format!(
                                "export default function WorkerWrapper(options) {{ return new {ctor}({url}, {}); }}",
                                worker_type_option(module)
                            )
                        }
                    }
                }
            }
            AssetTag::Css => {
                // A CSS module or a preprocessor file compiles on oj's CSS
                // pipeline; a plain `.css` is linked as written (a build
                // emits it compiled).
                let emits = matches!(self.mode, AssetMode::Build { server: false, .. });
                let stamp = self.styles.dev_stamp();
                let source = oj_server::read_style_source(slots, path).await?;
                let on_disk = path.is_file();
                let loaded = (!on_disk).then(|| source.clone());
                // Only the client build ships this compile. A dev page links
                // the sheet, and that `?direct` request runs every slot; the
                // import (and the server build's) runs them too when a plugin
                // takes the sheet, as in Vite, sparing a compile when none does.
                let slots = slots.filter(|s| emits || s.host.hook_wants_transform(id, &source));
                let source = oj_server::style_slot(slots, source, "pre").await?;
                let compiled = if is_css_module(&path_str) || !path_str.ends_with(".css") {
                    if let AssetMode::Dev { state, .. } = &self.mode {
                        state
                            .compiled_sheets
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Some(self.styles.compile(path, source.clone()).await?)
                } else {
                    None
                };
                let css = || {
                    compiled
                        .as_ref()
                        .map_or_else(|| source.clone(), |c| c.css.clone())
                };
                match &self.mode {
                    AssetMode::Dev {
                        css_urls, url_base, ..
                    } => {
                        if slots.is_some() {
                            let css = self.styles.tailwind(path, css()).await?;
                            let css = oj_server::style_slot(slots, css, "normal").await?;
                            self.styles
                                .keep_dev_sheet(path, css, stamp, loaded.as_deref());
                        }
                        let href = if path.is_file() {
                            self.url_for(path).await?
                        } else {
                            dev_id_url(url_base, id)
                        };
                        css_urls.lock().unwrap().link(id, href);
                    }
                    AssetMode::Build {
                        emitter,
                        server: false,
                        worker_chain,
                    } => {
                        if worker_chain.is_empty() {
                            emitter.css(path, css(), slots).await?;
                        } else {
                            // Vite's worker build emits the worker's sheet as
                            // an asset the page does not link.
                            emitter.css_asset(path, css(), slots).await?;
                        }
                    }
                    AssetMode::Build {
                        emitter,
                        server: true,
                        ..
                    } => {
                        if emitter.is_server() {
                            // `build.emitAssets`: the server bundle writes
                            // its chunks' sheets too, as a Worker's does.
                            emitter.css(path, css(), slots).await?;
                        } else if slots.is_some() {
                            let css = self.styles.tailwind(path, css()).await?;
                            oj_server::style_slot(slots, css, "normal").await?;
                        }
                    }
                }
                // A plain sheet's module is empty in a build, as vite:css-post
                // leaves it (`code = ""`): a chunk of sheets alone is then a
                // pure CSS chunk, dropped with its sheet handed to the chunks
                // importing it, with `import()` as with `import`. Dev keeps
                // an object for the module's default.
                compiled.map_or_else(
                    || match &self.mode {
                        AssetMode::Build { .. } => String::new(),
                        AssetMode::Dev { .. } => "export default {};".to_string(),
                    },
                    |c| c.code,
                )
            }
        }))
    }
}

impl StartAssetsPlugin {
    /// The emitter whose bundle's chunks get stylesheets: the client's, or a
    /// server's that emits its assets (a worker's sheets are assets, as
    /// Vite's worker build emits them).
    fn client_emitter(&self) -> Option<&Arc<Emitter>> {
        match &self.mode {
            AssetMode::Build {
                emitter,
                server: false,
                worker_chain,
            } if worker_chain.is_empty() => Some(emitter),
            AssetMode::Build {
                emitter,
                server: true,
                ..
            } if emitter.is_server() => Some(emitter),
            _ => None,
        }
    }
}

impl Plugin for StartAssetsPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:start-assets")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId
            | rolldown_plugin::HookUsage::Load
            | rolldown_plugin::HookUsage::RenderChunk
            | rolldown_plugin::HookUsage::AugmentChunkHash
            | rolldown_plugin::HookUsage::GenerateBundle
    }

    /// A public file's URL import, and rolldown's dynamic-import helper (the
    /// module a variable `import()` expands to imports).
    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if args.specifier == oj_compiler::glob::DYNAMIC_IMPORT_HELPER_ID {
            return Ok(Some(HookResolveIdOutput::from_id(
                oj_compiler::glob::DYNAMIC_IMPORT_HELPER_ID,
            )));
        }
        if args.specifier == crate::build::WASM_HELPER_ID {
            return Ok(Some(HookResolveIdOutput::from_id(
                crate::build::WASM_HELPER_ID,
            )));
        }
        Ok(self
            .public_asset_id(args.specifier)
            .map(HookResolveIdOutput::from_id))
    }

    /// vite:css-post's renderChunk for a client chunk: its stylesheet,
    /// named after it, written now so the bundle hooks see it.
    async fn render_chunk(
        &self,
        _ctx: &rolldown_plugin::PluginContext,
        args: &rolldown_plugin::HookRenderChunkArgs<'_>,
    ) -> rolldown_plugin::HookRenderChunkReturn {
        if let Some(emitter) = self.client_emitter() {
            emitter
                .chunk_sheet(&args.chunk, args.code.is_empty())
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(None)
    }

    /// vite:css-post's augmentChunkHash: a chunk's hash covers its sheet's
    /// name, so the chunk is renamed when only its CSS changes.
    async fn augment_chunk_hash(
        &self,
        _ctx: &rolldown_plugin::PluginContext,
        chunk: Arc<rolldown_common::RollupRenderedChunk>,
    ) -> rolldown_plugin::HookAugmentChunkHashReturn {
        Ok(self
            .client_emitter()
            .and_then(|emitter| emitter.chunk_sheet_name(chunk.filename.as_str())))
    }

    /// vite:css-post's generateBundle: the pure CSS chunks go, their
    /// importers take their sheets. After the plugins' own generateBundle
    /// (the host's), which see the chunks as Vite's user plugins do.
    async fn generate_bundle(
        &self,
        _ctx: &rolldown_plugin::PluginContext,
        args: &mut rolldown_plugin::HookGenerateBundleArgs<'_>,
    ) -> rolldown_plugin::HookNoopReturn {
        if let Some(emitter) = self.client_emitter() {
            emitter.drop_pure_chunks(args.bundle);
            if let Some(name) = &self.manifest {
                let manifest =
                    crate::build::vite_manifest(args.bundle, &self.root, &emitter.chunk_sheets());
                let source = serde_json::to_string_pretty(&manifest)
                    .map_err(|e| anyhow::anyhow!("the manifest: {e}"))?;
                args.bundle.retain(|out| out.filename() != name.as_str());
                args.bundle.push(rolldown_common::Output::Asset(Arc::new(
                    rolldown_common::OutputAsset {
                        immutable: false,
                        names: vec![],
                        original_file_names: vec![],
                        filename: name.as_str().into(),
                        source: rolldown_common::StrOrBytes::Str(source),
                    },
                )));
            }
        }
        Ok(())
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let id = args.id;
        if id == oj_compiler::glob::DYNAMIC_IMPORT_HELPER_ID {
            return Ok(Some(HookLoadOutput {
                code: arcstr::ArcStr::from(oj_compiler::glob::DYNAMIC_IMPORT_HELPER_JS),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }));
        }
        // Vite's wasm helper, as a `.wasm?init` module imports it: a server
        // bundle's reads the file beside the chunk, a browser's fetches it.
        if id == crate::build::WASM_HELPER_ID {
            let server = matches!(&self.mode, AssetMode::Build { server: true, .. });
            return Ok(Some(HookLoadOutput {
                code: arcstr::ArcStr::from(crate::build::wasm_helper_js(server)),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }));
        }
        // A public file's module: its URL under the base (vite:asset's
        // publicFileToBuiltUrl), with no map, as that plugin returns none.
        if let Some(rest) = id.strip_prefix(crate::build::PUBLIC_FILE_ID) {
            let base = match &self.mode {
                AssetMode::Build { emitter, .. } => emitter.base.clone(),
                AssetMode::Dev { url_base, .. } => url_base.clone(),
            };
            let public_dir = self.public_dir.clone().unwrap_or_default();
            let code = crate::build::public_file_module(&public_dir, rest, &base, false, false)
                .map_err(|e| oj_server::load_error::load_failed(self.name(), id, e))?;
            return Ok(Some(HookLoadOutput {
                code: arcstr::ArcStr::from(code),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }));
        }
        let path = Path::new(id.split('?').next().unwrap_or(id));
        // A `?url` sheet's compile, done by its `?url` module: what remains is
        // the module the "post" plugins see, empty as vite:css-post leaves it.
        if id.ends_with("?transform-only") && is_style_path(&path.to_string_lossy()) {
            return Ok(Some(HookLoadOutput {
                code: arcstr::ArcStr::from(""),
                module_type: Some(ModuleType::Js),
                side_effects: Some(rolldown_common::side_effects::HookSideEffects::NoTreeshake),
                ..Default::default()
            }));
        }
        let served = self.plugins.is_some() && super::host::is_served_stylesheet(id);
        if !served && (id.starts_with('\0') || !path.is_absolute()) {
            return Ok(None);
        }
        let code = self
            .module(id, path)
            .await
            .map_err(|e| oj_server::load_error::load_failed(self.name(), id, anyhow::anyhow!(e)))?;
        // A plain sheet stays in its chunk as well, as vite:css-post keeps
        // one: the chunk's modules then place its link.
        let plain = !id.contains('?') && is_style_path(id) && !is_css_module(id);
        // A sheet's module, a worker's and a `?raw` file's come with Vite's
        // empty map (its css, worker and asset plugins return one for those),
        // so they name no source in the chunk's sourcemap; any other asset's
        // (`?url`, a sheet's `?url` included, `?inline`, a bare svg) comes
        // with none, as vite:asset and vite:css return none for it, so the
        // chunk's map lists the asset's source.
        let path_str = path.to_string_lossy();
        let dev = matches!(self.mode, AssetMode::Dev { .. });
        let tag = asset_tag(&self.root, id.trim_start_matches('\0'), dev);
        let empty_map = (is_style_path(&path_str) && !matches!(tag, Some(AssetTag::Url)))
            || matches!(tag, Some(AssetTag::Raw | AssetTag::Worker { .. }));
        Ok(code.map(|code| HookLoadOutput {
            declared_module_size: None,
            code: arcstr::ArcStr::from(code),
            module_type: Some(ModuleType::Js),
            // A plugin-served sheet stays in its chunk, as Vite keeps CSS
            // modules (`no-treeshake`): UnoCSS finds its layers by the
            // chunk's modules.
            side_effects: (served || plain)
                .then_some(rolldown_common::side_effects::HookSideEffects::NoTreeshake),
            map: if empty_map {
                crate::build::vite_asset_map()
            } else {
                None
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin-served sheet's dev link, in Vite's `/@id/` spelling, names
    /// its id again.
    #[test]
    fn dev_id_urls_round_trip_the_id() {
        for id in [
            "\0virtual:theme.css",
            "/__uno.css",
            "\0virtual:a b.css?lang=css",
        ] {
            let url = dev_id_url("/base", id);
            assert!(url.starts_with("/base/@oj-start/id/"), "{url}");
            assert!(
                !url.contains('\0') && !url.contains('?') && !url.contains(' '),
                "{url}"
            );
            let rest = url.strip_prefix(&format!("/base{DEV_ID_BASE}")).unwrap();
            let decoded = rest.replace("%3F", "?").replace("%20", " ");
            assert_eq!(id_of_dev_url(&decoded), id);
        }
        assert_eq!(
            dev_id_url("", "\0virtual:theme.css"),
            "/@oj-start/id/__x00__virtual:theme.css"
        );
    }

    #[test]
    fn asset_imports_classify_like_vites_query_regexes() {
        use AssetTag::*;
        let cases: &[(&str, bool, Option<AssetTag>)] = &[
            ("/a/x.png", false, Some(Url)),
            ("/a/x.PNG", false, Some(Url)),
            // Vite's KNOWN_ASSET_TYPES beyond images: media, fonts, documents.
            ("/a/x.mp3", false, Some(Url)),
            ("/a/x.wav", false, Some(Url)),
            ("/a/x.ogg", false, Some(Url)),
            ("/a/x.MOV", false, Some(Url)),
            ("/a/x.eot", false, Some(Url)),
            ("/a/x.pdf", false, Some(Url)),
            ("/a/x.webmanifest", false, Some(Url)),
            ("/a/x.txt", false, Some(Url)),
            ("/a/x.wasm", false, Some(Url)),
            // Vite's wasm plugin takes `.wasm?init` alone; `?init` on another
            // asset means nothing to it, and the asset plugin serves the URL.
            ("/a/x.wasm?init", false, Some(WasmInit)),
            ("/a/x.WASM?init", true, Some(WasmInit)),
            ("/a/x.png?init", false, Some(Url)),
            ("/a/x.txt?raw", false, Some(Raw)),
            ("/a/x.svg", false, None),
            ("/a/x.svg?react", false, None),
            ("/a/x.mdx", false, None),
            ("/a/x.css", false, Some(Css)),
            ("/a/x.module.scss", false, Some(Css)),
            ("/a/x.ts?raw", false, Some(Raw)),
            // `?raw` wins over the extension, as Vite's rawRE check comes
            // first: an SVG's text, not its URL or component.
            ("/a/x.svg?raw", false, Some(Raw)),
            ("/a/x.md?raw", true, Some(Raw)),
            ("/a/x.svg?inline", false, Some(Inline)),
            ("/a/x.css?url", false, Some(Url)),
            ("/a/x.css?inline", false, Some(Inline)),
            ("/a/x.png?url&no-inline", false, Some(Url)),
            ("/a/x.png?no-inline&inline", false, Some(Url)),
            // noInlineRE is word-bounded, as inlineRE is.
            ("/a/x.png?url&no-inline=1", false, Some(Url)),
            ("/a/x.png?no-inline-x&inline", false, Some(Url)),
            ("/a/x.svg?inline=1", false, Some(Inline)),
            ("/a/x.png?url&inline", false, Some(Inline)),
            ("/a/x.ts?rawx", false, None),
            ("/a/x.ts?raw=1", false, None),
            ("\0/a/x.png", false, None),
        ];
        for (id, dev, want) in cases {
            assert_eq!(asset_tag(Path::new("/"), id, *dev), *want, "{id}");
        }
        assert_eq!(
            asset_tag(Path::new("/"), "/w.ts?worker&inline", false),
            Some(Worker {
                shared: false,
                form: WorkerForm::Inline
            })
        );
        assert_eq!(
            asset_tag(Path::new("/"), "/w.ts?worker&inline", true),
            Some(Worker {
                shared: false,
                form: WorkerForm::Module
            }),
            "unbundled dev ignores &inline"
        );
        assert_eq!(
            asset_tag(Path::new("/"), "/w.ts?sharedworker&url", true),
            Some(Worker {
                shared: true,
                form: WorkerForm::Url
            })
        );
        assert_eq!(
            asset_tag(Path::new("/"), "/w.ts?url&worker", false),
            Some(Worker {
                shared: false,
                form: WorkerForm::Url
            }),
            "any order"
        );
    }

    #[test]
    fn css_modules_and_style_paths() {
        assert!(is_css_module("/a/b.module.css"));
        assert!(is_css_module("/a/b.module.scss"));
        assert!(!is_css_module("/a/b.css"));
        assert!(is_style_path("/a/b.styl"));
        assert!(!is_style_path("/a/b.ts"));
    }

    #[test]
    fn css_url_sites_parse_like_vites_regex() {
        let css = r#"a{background:url( "./a.png" )} b{src:url(./f.woff2?v=1#x)} c{x:url('d.svg')} e{y:url()} f{url("unclosed)}"#;
        let urls: Vec<&str> = css_urls(css).iter().map(|u| u.url).collect();
        assert_eq!(urls, ["./a.png", "./f.woff2?v=1#x", "d.svg"]);
    }

    #[test]
    fn the_inline_worker_wrapper_matches_vites() {
        let module = inline_worker_module(false, "self.onmessage=()=>{}", true);
        assert!(
            module.starts_with("const jsContent = \"self.onmessage=()=>{}\";"),
            "{module}"
        );
        assert!(module.contains("URL.revokeObjectURL(import.meta.url);"));
        assert!(module.contains("new Worker(objURL, { type: \"module\", name: options?.name })"));
        // An iife worker (Vite's default format) is a classic script.
        let classic = inline_worker_module(false, "x", false);
        assert!(
            classic.contains("'(self.URL || self.webkitURL).revokeObjectURL(self.location.href);'"),
            "{classic}"
        );
        assert!(classic.contains("new Worker(objURL, { name: options?.name })"));
        assert!(!classic.contains("type: \"module\""));
        let shared = inline_worker_module(true, "x", true);
        assert!(
            shared.contains("new SharedWorker('data:text/javascript;charset=utf-8,'"),
            "{shared}"
        );
        assert!(!shared.contains("Blob"));
    }

    #[test]
    fn tailwind_runs_only_on_sheets_that_use_it() {
        assert!(needs_css_compile("@import \"tailwindcss\";"));
        assert!(needs_css_compile(".a { @apply p-4; }"));
        assert!(!needs_css_compile(".a { color: red }"));
    }
    /// Vite's `fileToDevUrl` inlines an `.svg` in dev when the build's
    /// `shouldInline` would: under `build.assetsInlineLimit`, no `no-inline`
    /// on the id, no `#` fragment, not a Git LFS placeholder; the form is
    /// `svgToDataURL`'s. Anything else keeps its url, and only an svg is
    /// inlined on its own.
    #[test]
    fn dev_inlines_a_small_svg_as_vites_file_to_dev_url_does() {
        let dir = std::env::temp_dir().join(format!("oj-dev-svg-inline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("dot.svg");
        std::fs::write(
            &small,
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><circle r=\"1\"/></svg>\n",
        )
        .unwrap();
        let big = dir.join("big.svg");
        std::fs::write(&big, format!("<svg>{}</svg>", "<g/>".repeat(2000))).unwrap();
        let lfs = dir.join("lfs.svg");
        std::fs::write(
            &lfs,
            "version https://git-lfs.github.com/spec/v1\noid sha256:0\n",
        )
        .unwrap();
        let png = dir.join("dot.png");
        std::fs::write(&png, b"png").unwrap();
        let id = |p: &std::path::Path, q: &str| format!("{}{q}", p.display());

        assert_eq!(
            dev_svg_inline(&small, &id(&small, ""), 4096).as_deref(),
            Some("data:image/svg+xml,%3csvg%20xmlns='http://www.w3.org/2000/svg'%3e%3ccircle%20r='1'/%3e%3c/svg%3e"),
            "a small svg, bare"
        );
        assert!(
            dev_svg_inline(&small, &id(&small, "?url"), 4096).is_some(),
            "`?url` too"
        );
        assert!(
            dev_svg_inline(&small, &id(&small, "?url&no-inline"), 4096).is_none(),
            "`no-inline` keeps the url"
        );
        assert!(
            dev_svg_inline(&small, &id(&small, "?url&no-inline=1"), 4096).is_none(),
            "`no-inline=1` too (Vite's noInlineRE is word-bounded)"
        );
        assert!(
            dev_svg_inline(&small, &id(&small, "#top"), 4096).is_none(),
            "a fragment keeps the url"
        );
        assert!(
            dev_svg_inline(&big, &id(&big, ""), 4096).is_none(),
            "over the limit"
        );
        assert!(
            dev_svg_inline(&big, &id(&big, ""), 1 << 20).is_some(),
            "under a raised limit"
        );
        let size = std::fs::metadata(&small).unwrap().len();
        assert!(
            dev_svg_inline(&small, &id(&small, ""), size).is_none(),
            "the limit is exclusive"
        );
        assert!(
            dev_svg_inline(&lfs, &id(&lfs, ""), 4096).is_none(),
            "a Git LFS placeholder"
        );
        assert!(
            dev_svg_inline(&png, &id(&png, ""), 4096).is_none(),
            "only an svg"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_inline_limit_is_the_clients_then_the_builds_then_vites_default() {
        let with = |build: Option<oj_config::BuildConfig>| oj_config::OjConfig {
            build,
            ..Default::default()
        };
        assert_eq!(client_inline_limit(&with(None)), 4096);
        assert_eq!(
            client_inline_limit(&with(Some(oj_config::BuildConfig {
                assets_inline_limit: Some(1000),
                ..Default::default()
            }))),
            1000
        );
        assert_eq!(
            client_inline_limit(&with(Some(oj_config::BuildConfig {
                assets_inline_limit: Some(1000),
                assets_inline_limit_envs: Some(serde_json::json!({ "client": 10, "ssr": 2000 })),
                ..Default::default()
            }))),
            10
        );
    }
}
