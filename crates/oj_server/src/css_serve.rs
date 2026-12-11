use super::*;
use crate::css_engine::CssDeps;
use std::borrow::Cow;

/// The compiled stylesheet as `text/css` (Vite's `?direct` / raw `<link>` request).
pub(crate) async fn serve_css_direct(state: &Arc<ServerState>, file: &Path, url: &str) -> Response {
    let url = format!("{url}?direct");
    let css = match ensure_module(state, file, &url).await {
        Ok((_, module)) => {
            let id = format!("{}?direct", file.display());
            css_post(state, file, &url, &id, Cow::Borrowed(&module.code)).await
        }
        Err(err) => Err(err),
    };
    match css {
        Ok(css) => (
            [
                (header::CONTENT_TYPE, "text/css"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            css,
        )
            .into_response(),
        Err(err) => {
            send_error(state, &err);
            (StatusCode::INTERNAL_SERVER_ERROR, format!("oj: {err}")).into_response()
        }
    }
}

/// An inline `<style>` or `style` attribute the dev HTML transform lifted out
/// of a page, compiled as Vite's devHtmlHook runs it through the client plugin
/// container. `id` is its html-proxy url (`/index.html?html-proxy&direct&index=0.css`,
/// `\0/page?html-proxy&inline-css&style-attr&index=1.css` for a page with no
/// file). Plugin transforms see Vite's id for it: the page file plus the
/// query, or the `\0` id as is. A sheet then compiles like a `.css` file beside
/// its page; an attribute's declarations go through the plugin transforms and
/// the app's PostCSS plugins and get their urls rebased, as text, and their
/// quotes escaped as vite:css-post records them.
pub(crate) async fn compile_html_style(
    state: &Arc<ServerState>,
    id: &str,
    code: String,
) -> Result<String, String> {
    let (page, query) = id.split_once('?').unwrap_or((id, ""));
    let virtual_page = page.starts_with('\0');
    let page = page.trim_start_matches('\0');
    let page_file = if Path::new(page).starts_with(&state.root) {
        PathBuf::from(page)
    } else {
        state.root.join(page.trim_start_matches('/'))
    };
    let transform_id = if virtual_page {
        id.to_string()
    } else {
        format!("{}?{query}", page_file.display())
    };
    // A page with no file is `/@id/__x00__<page>` (Vite's url for its `\0`
    // id), a directory nothing is on disk under: its relative urls resolve
    // nowhere and stay as written, as under Vite.
    let url = if virtual_page {
        format!("/@id/__x00__{page}?{query}")
    } else {
        format!("{}?{query}", url_of(&state.root, &page_file))
    };
    if query.split('&').any(|kv| kv == "style-attr") {
        // Vite's PostCSS pass parses the declarations as a root of their own:
        // the app's plugins run first, the url rewrite last.
        let code = plugin_transform(state, &page_file, &transform_id, code, false)
            .await?
            .code;
        let code = if state.has_postcss {
            run_css_engine(state, &url, &code).await?
        } else {
            code
        };
        let css = oj_css::rewrite_style_attribute_dev(&url, &code, &state.css_resolve.as_ref());
        return Ok(css.replace('"', "&quot;"));
    }
    let file = PathBuf::from(format!("{}.css", page_file.display()));
    let (_, module) = ensure_module_as(state, &file, &url, Some(code), Some(&transform_id)).await?;
    let css = css_post(
        state,
        &page_file,
        &url,
        &transform_id,
        Cow::Borrowed(&module.code),
    )
    .await?;
    Ok(String::from_utf8_lossy(&css).into_owned())
}

/// A stylesheet's "post" plugins (enforce or order "post"), on what Vite's
/// vite:css-post serves in dev: the CSS itself for a `?direct` request, the
/// JS module for an import. The sheet's other slots ran in its compile. The
/// output is the cache's own bytes: a hit copies nothing, and `code` is
/// copied only when the plugins run.
pub(crate) async fn css_post(
    state: &ServerState,
    file: &Path,
    url: &str,
    id: &str,
    code: Cow<'_, str>,
) -> Result<Bytes, String> {
    let input = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        code.hash(&mut h);
        h.finish()
    };
    if let Some((_, out)) = state
        .css_post
        .lock()
        .unwrap()
        .get(id)
        .filter(|(at, _)| *at == input)
    {
        return Ok(out.clone());
    }
    let is_dep = is_dep_module(url, file);
    let t =
        plugin_transform_phase(state, file, id, code.into_owned(), is_dep, Some("post")).await?;
    // The sheet's imports, as its compile's watch files are: kept for
    // `register_in_graph`, which sets the sheet's imports each time it is
    // served, a cached post output included.
    {
        let sheet = crate::module_pipeline::graph_url(url);
        let mut post_watch = state.post_watch.lock().unwrap();
        if t.watch_files.is_empty() {
            post_watch.remove(sheet);
        } else {
            post_watch.insert(sheet.to_string(), t.watch_files.clone());
        }
        drop(post_watch);
        for p in &t.watch_files {
            ensure_watched_file(state, Path::new(p));
            let node = if is_style_url(sheet) {
                crate::hmr::watch_node(state, Path::new(p))
            } else {
                crate::hmr::watch_url_node(state, Path::new(p))
            };
            state
                .graph
                .lock()
                .unwrap()
                .add_import(Path::new(sheet), &node);
        }
    }
    let out = Bytes::from(t.code);
    state
        .css_post
        .lock()
        .unwrap()
        .insert(id.to_string(), (input, out.clone()));
    Ok(out)
}

pub(crate) async fn serve_css_wrapper(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
) -> Response {
    let module = match ensure_module(state, file, url).await {
        Ok((_, module)) => module,
        Err(err) => {
            send_error(state, &err);
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("oj: {err}")).into_response();
        }
    };
    // CSS module: class map as default plus a named export per identifier-safe
    // class (Vite's dataToEsm); an unscoped module file still exports its (empty) map.
    let exports = if module.css_exports.is_empty() && !oj_css::is_css_module(url) {
        "export default void 0;\n".to_string()
    } else {
        oj_css::css_modules_esm(&module.css_exports)
    };
    // Plain stylesheets self-accept; a CSS module does not (its exports change
    // on edit), so the importing component is the boundary (Vite's css plugin).
    let accept = if module.is_boundary {
        "import.meta.hot.accept(() => {});\n"
    } else {
        ""
    };
    let body = format!(
        "import {{ createHotContext as __oj_hot, updateStyle as __oj_updateStyle, removeStyle as __oj_removeStyle }} from {client:?};\n\
         import.meta.hot = __oj_hot({url:?});\n\
         __oj_updateStyle({url:?}, {css});\n\
         {exports}\
         {accept}\
         import.meta.hot.prune(() => __oj_removeStyle({url:?}));\n",
        css = serde_json::to_string(&module.code).unwrap(),
        client = state.oj_paths.client,
    );
    let body = match css_post(state, file, url, &file.to_string_lossy(), Cow::Owned(body)).await {
        Ok(body) => body,
        Err(err) => {
            send_error(state, &err);
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("oj: {err}")).into_response();
        }
    };
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

pub fn has_postcss_config(root: &Path) -> bool {
    find_postcss_config(root).is_some()
}

/// The PostCSS config applying to `root`, found the way postcss-load-config does:
/// config files or a package.json `postcss` key, from `root` up to the workspace root (nearest wins).
pub fn find_postcss_config(root: &Path) -> Option<PathBuf> {
    const NAMES: &[&str] = &[
        "postcss.config.js",
        "postcss.config.mjs",
        "postcss.config.cjs",
        "postcss.config.ts",
        "postcss.config.mts",
        "postcss.config.cts",
        ".postcssrc",
        ".postcssrc.json",
        ".postcssrc.js",
        ".postcssrc.mjs",
        ".postcssrc.cjs",
        ".postcssrc.ts",
        ".postcssrc.mts",
        ".postcssrc.cts",
    ];
    let stop = workspace_root(root);
    let mut dir = Some(root);
    while let Some(d) = dir {
        for name in NAMES {
            let p = d.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        let pkg = d.join("package.json");
        if let Ok(text) = std::fs::read_to_string(&pkg) {
            if serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .is_some_and(|v| v.get("postcss").is_some_and(|p| !p.is_null()))
            {
                return Some(pkg);
            }
        }
        if d == stop {
            break;
        }
        dir = d.parent();
    }
    None
}

pub(crate) async fn run_css_engine(
    state: &Arc<ServerState>,
    url: &str,
    source: &str,
) -> Result<String, String> {
    let engine = lazy_engine(state, EngineKind::Tailwind).await?;
    engine.compile(source, url).await
}

pub(crate) fn is_preprocessor(url: &str) -> bool {
    sidecar::preprocess_lang(url).is_some()
}

/// A dependency module (dep/CJS-interop path): JS under node_modules, by url or
/// by the real path an /@fs/ url names. TS/JSX-extension files are always source,
/// even outside the root; a linked workspace package realpaths outside
/// node_modules and is source, as in Vite's optimizer.
pub(crate) fn is_dep_module(url: &str, file: &Path) -> bool {
    let src_ext = matches!(
        file.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "jsx" | "mts" | "cts")
    );
    !src_ext
        && (url.contains("/node_modules/")
            || (url.starts_with("/@fs/")
                && file.components().any(|c| c.as_os_str() == "node_modules")))
}

/// Stylesheet extensions (public: the in-process Start module host classifies
/// resolved paths with the same rule the dev server uses).
pub fn is_style_ext(ext: &str) -> bool {
    matches!(
        ext,
        "css" | "scss" | "sass" | "less" | "styl" | "stylus" | "pcss" | "postcss" | "sss"
    )
}

pub(crate) fn is_style_url(url: &str) -> bool {
    let f = url.split('?').next().unwrap_or(url);
    std::path::Path::new(f)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_style_ext)
}

pub(crate) async fn run_preprocess_engine(
    state: &Arc<ServerState>,
    url: &str,
    source: &str,
    options: serde_json::Value,
) -> Result<String, String> {
    let engine = lazy_engine(state, EngineKind::Preprocess).await?;
    engine.compile_with(source, url, options).await
}

pub(crate) async fn run_svelte_engine(
    state: &Arc<ServerState>,
    url: &str,
    source: &str,
) -> Result<String, String> {
    let engine = lazy_engine(state, EngineKind::Svelte).await?;
    engine.compile(source, url).await
}

/// Tailwind sheets as last compiled, by url. Vite keeps a CSS module's
/// transform in its module graph until a file it depends on changes; a
/// Tailwind sheet depends on every source it scans, so any watched change
/// moves the generation and the next request compiles again. Without it,
/// every request compiled: the eager crawl and the page's own fetch on a
/// cold load, and each reload after.
#[derive(Default)]
pub(crate) struct TailwindSheets {
    generation: std::sync::atomic::AtomicU64,
    sheets: Mutex<HashMap<String, Sheet>>,
}

struct Sheet {
    source: u64,
    generation: u64,
    css: Arc<str>,
}

impl TailwindSheets {
    /// A watched file changed.
    pub(crate) fn invalidate(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The sheet compiled for `url`: its import, `?direct` and `?inline`
    /// forms are one compile, as Vite's transform cache keys them by file.
    fn get(&self, url: &str, source: u64) -> Option<Arc<str>> {
        let generation = self.generation();
        let sheets = self.sheets.lock().unwrap();
        let sheet = sheets.get(crate::module_pipeline::sheet_url(url))?;
        (sheet.source == source && sheet.generation == generation).then(|| Arc::clone(&sheet.css))
    }

    /// `generation` is the one read before the compile started: a change
    /// landing mid-compile leaves the sheet stale, never fresh.
    fn put(&self, url: &str, source: u64, generation: u64, css: Arc<str>) {
        self.sheets.lock().unwrap().insert(
            crate::module_pipeline::sheet_url(url).to_string(),
            Sheet {
                source,
                generation,
                css,
            },
        );
    }
}

/// The sheet's text hashed once: the first eight bytes key the sheets of
/// this process, the whole hash the entry on disk.
fn source_digest(source: &str) -> (u64, oj_cache::SourceHash) {
    let hash = oj_cache::source_hash(source.as_bytes());
    (u64::from_le_bytes(hash[..8].try_into().unwrap()), hash)
}

/// What a compile reads outside the files it declares: the root (an entry
/// stamps the files of the app that wrote it, so a copy of the app, or
/// another app under one `OJ_CACHE_DIR`, must not read it), the mode the
/// toolchain sees (Tailwind's own switches and browserslist's with it) and
/// the PostCSS config's path, which decides whether the config or Tailwind
/// v4's compiler runs. Part of the sheet cache's key.
fn sheet_env(root: &Path, postcss_config: Option<&Path>) -> String {
    let mut env = format!("dev\0{}", root.display());
    for name in [
        "NODE_ENV",
        "TAILWIND_MODE",
        "TAILWIND_DISABLE_TOUCH",
        "BROWSERSLIST",
        "BROWSERSLIST_ENV",
        "BROWSERSLIST_CONFIG",
    ] {
        env.push('\0');
        if let Some(value) = oj_env::get().var(name) {
            env.push_str(value);
        }
    }
    env.push('\0');
    if let Some(config) = postcss_config {
        env.push_str(&config.to_string_lossy());
    }
    env
}

/// The files a compile reads without declaring them, stamped beside its
/// deps: the PostCSS config; what pins the installed toolchain (the
/// package.json, the lockfiles, npm's installed-tree record) and the
/// package.json of each toolchain package the compile ran on; the Tailwind
/// config's names, which Tailwind 3 declares only once one exists (a config
/// created later is then a change), under the root and under the launch
/// directory, where Tailwind 3 looks; browserslist's files, which
/// autoprefixer reads from the sheet's directory up; the root's .gitignore
/// and the repository's exclude file, which shape what Tailwind v4's scanner
/// reads. A package the lockfiles do not pin, linked from a workspace and
/// edited in place, is not seen.
fn sheet_undeclared_inputs(
    root: &Path,
    sheet: &Path,
    postcss_config: Option<&Path>,
    packages: &[PathBuf],
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = [
        "package.json",
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lockb",
        "bun.lock",
        "node_modules/.package-lock.json",
        "tailwind.config.js",
        "tailwind.config.cjs",
        "tailwind.config.mjs",
        "tailwind.config.ts",
        "tailwind.config.cts",
        "tailwind.config.mts",
        ".gitignore",
        ".git/info/exclude",
    ]
    .iter()
    .map(|name| root.join(name))
    .collect();
    if let Ok(cwd) = std::env::current_dir() {
        if cwd != root {
            for name in [
                "tailwind.config.js",
                "tailwind.config.cjs",
                "tailwind.config.mjs",
                "tailwind.config.ts",
                "tailwind.config.cts",
                "tailwind.config.mts",
            ] {
                files.push(cwd.join(name));
            }
        }
    }
    // browserslist's findConfigFile: from the sheet's directory up.
    let mut dir = sheet.parent();
    while let Some(d) = dir {
        files.push(d.join(".browserslistrc"));
        files.push(d.join("browserslist"));
        if d == root || !d.starts_with(root) {
            break;
        }
        dir = d.parent();
    }
    files.extend(postcss_config.map(Path::to_path_buf));
    files.extend(packages.iter().cloned());
    files
}

/// A `dir-dependency` expanded for the sheet cache: the files the glob names
/// now, as the watcher's expansion names them.
fn expand_dir_glob(dir: &Path, glob: &str) -> Vec<PathBuf> {
    css_dep_files_with(
        CssDeps {
            dirs: vec![(dir.to_path_buf(), glob.to_string())],
            ..Default::default()
        },
        None,
        true,
    )
}

/// The sheet's file, from its url.
fn sheet_file(root: &Path, url: &str) -> PathBuf {
    let path = sheet_url(url);
    match path.strip_prefix("/@fs/") {
        Some(fs) => PathBuf::from(format!("/{fs}")),
        None => root.join(path.trim_start_matches('/')),
    }
}

/// The compile's deps as the entry stamps them. Nothing under oj's own
/// cache directory is an input: Tailwind v4's scanner takes it for a source
/// directory when no .gitignore covers it, and the files there move on
/// every start (the engine modules written at boot, the crawl's snapshot),
/// which would miss the entry on every start.
fn sheet_deps_of(root: &Path, deps: &CssDeps) -> oj_cache::css_sheet::SheetDeps {
    let cache = oj_cache::cache_base(root);
    oj_cache::css_sheet::SheetDeps {
        files: deps
            .files
            .iter()
            .filter(|f| !f.starts_with(&cache))
            .cloned()
            .collect(),
        dirs: deps
            .dirs
            .iter()
            .filter(|(dir, _)| !dir.starts_with(&cache))
            .cloned()
            .collect(),
    }
}

fn css_deps_of(deps: oj_cache::css_sheet::SheetDeps) -> CssDeps {
    CssDeps {
        files: deps.files,
        dirs: deps.dirs,
        packages: Vec::new(),
    }
}

/// A Tailwind sheet compiled, with the files its `@import`s inlined. Under a
/// PostCSS config, Vite's compileCSS runs postcss-import ahead of the app's
/// plugins (Tailwind v3 resolves no `@import`); without one, Tailwind v4's
/// compiler resolves them itself.
pub(crate) async fn compile_tailwind(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
    source: &str,
) -> Result<(String, Vec<PathBuf>), String> {
    // The sheet's own url, as the page links it and HMR updates it (not a
    // `?direct` or `?inline` request's).
    state
        .tailwind_urls
        .lock()
        .unwrap()
        .insert(sheet_url(url).to_string());
    let mut imported = Vec::new();
    let inlined;
    let source = if state.has_postcss {
        inlined = oj_css::inline_imports_collecting(
            source,
            file,
            &state.css_resolve.as_ref(),
            &mut imported,
        )?;
        &*inlined
    } else {
        source
    };
    let css = compile_tailwind_sheet(state, url, source).await?;
    Ok((css, imported))
}

async fn compile_tailwind_sheet(
    state: &Arc<ServerState>,
    url: &str,
    source: &str,
) -> Result<String, String> {
    let (digest, source_hash) = source_digest(source);
    let sheets = &state.tailwind_sheets;
    if let Some(css) = sheets.get(url, digest) {
        return Ok(css.to_string());
    }
    // One compile per sheet at a time: the crawl and the page ask together.
    let lock = {
        let mut locks = state.compile_locks.lock().unwrap();
        Arc::clone(
            locks
                .entry(format!(
                    "tailwind:{}",
                    crate::module_pipeline::sheet_url(url)
                ))
                .or_default(),
        )
    };
    let _guard = lock.lock().await;
    if let Some(css) = sheets.get(url, digest) {
        return Ok(css.to_string());
    }
    let generation = sheets.generation();
    // The sheet as the last compile of this text left it, on disk from an
    // earlier start of this server or an earlier generation of this one,
    // while every file that compile read reads the same: served with no
    // engine. A stat of each scanned file and a walk of each glob's
    // directory, not a compile.
    let postcss_config = find_postcss_config(&state.root);
    let env = sheet_env(&state.root, postcss_config.as_deref());
    let key = sheet_url(url).to_string();
    let cached = {
        let store = Arc::clone(&state.sheet_store);
        let (key, env) = (key.clone(), env.clone());
        tokio::task::spawn_blocking(move || {
            let inputs = oj_cache::css_sheet::SheetInputs {
                url: &key,
                text: &source_hash,
                env: &env,
            };
            store.lookup(&inputs, &expand_dir_glob)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
    };
    match cached {
        Ok(hit) => {
            crate::boot_phase(&format!("tailwind sheet {key} from cache (no engine)"));
            watch_css_deps(state, css_deps_of(hit.deps)).await;
            let css: Arc<str> = hit.css.into();
            sheets.put(url, digest, generation, Arc::clone(&css));
            return Ok(css.to_string());
        }
        Err(why) => crate::boot_phase(&format!("tailwind sheet {key} cache miss: {why}")),
    }
    let started = state.sheet_store.clock();
    let engine = lazy_engine(state, EngineKind::Tailwind).await?;
    let (css, deps) = engine.compile_tracked(source, url).await?;
    crate::boot_phase(&format!("tailwind sheet {key} compiled (engine)"));
    let css: Arc<str> = css.into();
    sheets.put(url, digest, generation, Arc::clone(&css));
    store_sheet(
        state,
        key,
        env,
        source_hash,
        &css,
        &deps,
        postcss_config.as_deref(),
        started,
        generation,
    );
    watch_css_deps(state, deps).await;
    Ok(css.to_string())
}

/// Writes the compile to the sheet cache, off the request: stamping the
/// scanned files reads each one. Not when a change the watcher delivered
/// moved the generation since the compile started, nor (the store's own
/// check) when a stamped file was written at or after `started`: the
/// compile may have read either side of it.
#[allow(clippy::too_many_arguments)]
fn store_sheet(
    state: &Arc<ServerState>,
    key: String,
    env: String,
    source_hash: oj_cache::SourceHash,
    css: &Arc<str>,
    deps: &CssDeps,
    postcss_config: Option<&Path>,
    started: std::time::SystemTime,
    generation: u64,
) {
    let store = Arc::clone(&state.sheet_store);
    let sheets_generation = {
        let state = Arc::clone(state);
        move || state.tailwind_sheets.generation()
    };
    let css = Arc::clone(css);
    let sheet_deps = sheet_deps_of(&state.root, deps);
    let also = sheet_undeclared_inputs(
        &state.root,
        &sheet_file(&state.root, &key),
        postcss_config,
        &deps.packages,
    );
    tokio::task::spawn_blocking(move || {
        if sheets_generation() != generation {
            return;
        }
        let inputs = oj_cache::css_sheet::SheetInputs {
            url: &key,
            text: &source_hash,
            env: &env,
        };
        store.store(&inputs, &css, &sheet_deps, &also, started, &expand_dir_glob);
    });
}

/// Vite's compileCSS hands a sheet's PostCSS deps to the watcher
/// (`addWatchFile`), so an edit to a scanned source outside the root still
/// moves the sheet's generation. The root watch covers the rest. As with
/// chokidar's `add`, a watch takes effect a moment after it is asked for.
async fn watch_css_deps(state: &Arc<ServerState>, deps: CssDeps) {
    let root = state.root.clone();
    // Everything under the root is watched already: nothing to expand.
    if deps.files.iter().all(|f| f.starts_with(&root))
        && deps.dirs.iter().all(|(dir, _)| dir.starts_with(&root))
    {
        return;
    }
    let files = tokio::task::spawn_blocking(move || outside_root_deps(&root, deps))
        .await
        .unwrap_or_default();
    for file in files {
        ensure_watched_file(state, &file);
    }
}

/// The dep files outside `root`, one per directory (the watcher watches
/// directories); the root watch covers the rest.
fn outside_root_deps(root: &Path, deps: CssDeps) -> Vec<PathBuf> {
    let mut dirs = std::collections::HashSet::new();
    css_dep_files(deps, Some(root))
        .into_iter()
        .filter(|p| {
            !p.starts_with(root) && !p.components().any(|c| c.as_os_str() == "node_modules")
        })
        .filter(|p| p.parent().is_some_and(|d| dirs.insert(d.to_path_buf())))
        .collect()
}

/// A compile's deps as files, as Vite's compileCSS collects them: a
/// `dir-dependency` expands as its globSync does, files under `dir` matching
/// `glob` with no node_modules and no dotfiles; a linked directory is
/// walked, as fast-glob and Tailwind's scanner walk it, each real directory
/// once. `prune` is a subtree left out (already watched).
pub(crate) fn css_dep_files(deps: CssDeps, prune: Option<&Path>) -> Vec<PathBuf> {
    css_dep_files_with(deps, prune, false)
}

/// [`css_dep_files`] with `dot`: dot entries walked and matched too (`.git`
/// aside), as Tailwind v4's scanner reads them, and every `.gitignore` met
/// named whether or not the glob matches it, as it shapes what the scanner
/// reads. The sheet cache expands with it; the watcher without, as Vite's
/// globSync. A glob with no `**` reaches as deep as it has segments.
pub(crate) fn css_dep_files_with(deps: CssDeps, prune: Option<&Path>, dot: bool) -> Vec<PathBuf> {
    let mut out = deps.files;
    let mut seen = std::collections::HashSet::new();
    for (dir, glob) in deps.dirs {
        if prune.is_some_and(|p| dir.starts_with(p)) {
            continue;
        }
        let Ok(matcher) = globset::GlobBuilder::new(&glob)
            .literal_separator(true)
            .build()
            .map(|g| g.compile_matcher())
        else {
            continue;
        };
        let depth_cap = (!glob.contains("**")).then(|| glob.split('/').count());
        seen.clear();
        let mut stack = vec![(dir.clone(), 1usize)];
        while let Some((at, depth)) = stack.pop() {
            if let Ok(real) = std::fs::canonicalize(&at) {
                if !seen.insert(real) {
                    continue;
                }
            }
            let Ok(entries) = std::fs::read_dir(&at) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name == "node_modules" || name == ".git" || (!dot && name.starts_with('.')) {
                    continue;
                }
                let path = entry.path();
                if prune.is_some_and(|p| path == p) {
                    continue;
                }
                let file_type = entry.file_type();
                let is_dir = match file_type {
                    Ok(t) if t.is_symlink() => path.is_dir(),
                    Ok(t) => t.is_dir(),
                    Err(_) => false,
                };
                if is_dir {
                    if depth_cap.is_none_or(|cap| depth < cap) {
                        stack.push((path, depth + 1));
                    }
                } else if (dot && name == ".gitignore")
                    || path
                        .strip_prefix(&dir)
                        .is_ok_and(|rel| matcher.is_match(rel))
                {
                    out.push(path);
                }
            }
        }
    }
    out
}

pub(crate) enum EngineKind {
    Tailwind,
    Preprocess,
    Svelte,
}

/// The dev engine of `kind`, booted on first use.
pub(crate) async fn lazy_engine(
    state: &ServerState,
    kind: EngineKind,
) -> Result<&Arc<CssEngine>, String> {
    let cell = match kind {
        EngineKind::Tailwind => &state.tailwind,
        EngineKind::Preprocess => &state.preprocess,
        EngineKind::Svelte => &state.svelte,
    };
    cell.get_or_try_init(|| async {
        let root = &state.root;
        let registry = Some(state.engine_registry.clone());
        match kind {
            EngineKind::Tailwind => CssEngine::tailwind(root, registry).await,
            EngineKind::Preprocess => CssEngine::preprocess(root, registry).await,
            EngineKind::Svelte => CssEngine::svelte(root, registry).await,
        }
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tailwind_sheet_tests {
    use super::*;

    #[test]
    fn a_sheet_serves_until_its_source_or_a_watched_file_changes() {
        let sheets = TailwindSheets::default();
        let src = source_digest("@tailwind utilities;").0;
        assert!(sheets.get("/src/index.css", src).is_none());

        let generation = sheets.generation();
        sheets.put("/src/index.css", src, generation, "a{}".into());
        assert_eq!(sheets.get("/src/index.css", src).as_deref(), Some("a{}"));
        assert!(sheets.get("/src/other.css", src).is_none());
        assert!(sheets
            .get("/src/index.css", source_digest("@tailwind base;").0)
            .is_none());

        sheets.invalidate();
        assert!(sheets.get("/src/index.css", src).is_none());
    }

    /// Vite keys a stylesheet's transform by its file: the import, the
    /// page's `?direct` fetch and an `?inline` import are one compile, where
    /// each form compiled on its own (a `?direct` fetch after every HMR css
    /// update ran the whole pipeline again).
    #[test]
    fn a_sheets_direct_and_inline_forms_share_its_compile() {
        let sheets = TailwindSheets::default();
        let src = source_digest("@tailwind utilities;").0;
        sheets.put("/src/index.css", src, sheets.generation(), "a{}".into());
        for form in ["/src/index.css?direct", "/src/index.css?inline"] {
            assert_eq!(sheets.get(form, src).as_deref(), Some("a{}"), "{form}");
        }
        assert!(
            sheets.get("/src/index.css?t=1", src).is_none(),
            "another query is another url"
        );
        sheets.put(
            "/src/other.css?direct",
            src,
            sheets.generation(),
            "b{}".into(),
        );
        assert_eq!(sheets.get("/src/other.css", src).as_deref(), Some("b{}"));
    }

    #[test]
    fn outside_root_deps_expand_dir_globs_and_skip_the_root() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let root = base.join("app");
        let pkg = base.join("packages/ui");
        for dir in [
            root.join("src"),
            pkg.join("src/deep"),
            pkg.join("node_modules/x"),
            pkg.join(".cache"),
            base.join("shared"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // A linked directory under a content dir is walked, as fast-glob
        // walks it; the link back to the root is not walked twice.
        std::os::unix::fs::symlink(base.join("shared"), pkg.join("src/linked")).unwrap();
        std::os::unix::fs::symlink(&pkg, pkg.join("src/self")).unwrap();
        for file in [
            root.join("src/App.tsx"),
            pkg.join("src/Button.tsx"),
            pkg.join("src/deep/Card.tsx"),
            pkg.join("src/notes.md"),
            pkg.join("node_modules/x/y.tsx"),
            pkg.join(".cache/z.tsx"),
            base.join("theme.css"),
            base.join("shared/Linked.tsx"),
        ] {
            std::fs::write(file, "").unwrap();
        }
        let deps = CssDeps {
            files: vec![base.join("theme.css"), root.join("src/App.tsx")],
            dirs: vec![
                (pkg.clone(), "**/*.{ts,tsx}".into()),
                (base.clone(), "app/**/*.tsx".into()),
                (root.join("src"), "**/*.tsx".into()),
            ],
            packages: Vec::new(),
        };
        let mut got = outside_root_deps(&root, deps);
        got.sort();
        assert_eq!(
            got,
            vec![
                pkg.join("src/Button.tsx"),
                pkg.join("src/deep/Card.tsx"),
                pkg.join("src/linked/Linked.tsx"),
                base.join("theme.css"),
            ]
        );
    }

    /// The entry's key beside the files: two apps with one sheet url never
    /// read each other's entry (the stamps name one app's files), nor a
    /// serve under another PostCSS config path or mode.
    #[test]
    fn the_sheet_key_binds_the_root_the_mode_and_the_config_path() {
        let a = sheet_env(Path::new("/apps/a"), None);
        assert_ne!(a, sheet_env(Path::new("/apps/b"), None));
        assert_ne!(
            a,
            sheet_env(
                Path::new("/apps/a"),
                Some(Path::new("/apps/a/postcss.config.js"))
            )
        );
        assert_eq!(a, sheet_env(Path::new("/apps/a"), None));
        for name in [
            "NODE_ENV",
            "TAILWIND_MODE",
            "TAILWIND_DISABLE_TOUCH",
            "BROWSERSLIST",
            "BROWSERSLIST_ENV",
        ] {
            let value = oj_env::get().var(name).unwrap_or("");
            assert!(a.contains(&format!("\0{value}")), "{name}");
        }
    }

    /// What a compile reads without declaring it, stamped with its deps:
    /// absent files among them, so one created later is a change.
    #[test]
    fn the_undeclared_inputs_name_the_lockfiles_the_configs_and_the_packages() {
        let root = Path::new("/apps/a");
        let packages = vec![PathBuf::from(
            "/apps/a/node_modules/tailwindcss/package.json",
        )];
        let files = sheet_undeclared_inputs(
            root,
            Path::new("/apps/a/src/styles/index.css"),
            Some(Path::new("/ws/postcss.config.js")),
            &packages,
        );
        for rel in [
            "package.json",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "bun.lockb",
            "bun.lock",
            "node_modules/.package-lock.json",
            "tailwind.config.js",
            "tailwind.config.cjs",
            "tailwind.config.mjs",
            "tailwind.config.ts",
            "tailwind.config.cts",
            "tailwind.config.mts",
            ".gitignore",
            ".git/info/exclude",
            ".browserslistrc",
            "browserslist",
            "src/.browserslistrc",
            "src/browserslist",
            "src/styles/.browserslistrc",
            "src/styles/browserslist",
        ] {
            assert!(files.contains(&root.join(rel)), "{rel}");
        }
        assert!(files.contains(&PathBuf::from("/ws/postcss.config.js")));
        assert!(files.contains(&packages[0]));
        assert!(
            !files
                .iter()
                .any(|f| f.starts_with("/apps/a/..") || f == Path::new("/.browserslistrc")),
            "nothing above the root: {files:?}"
        );
        assert_eq!(
            sheet_file(root, "/src/index.css?direct"),
            PathBuf::from("/apps/a/src/index.css")
        );
        assert_eq!(
            sheet_file(root, "/@fs/pkg/theme.css"),
            PathBuf::from("/pkg/theme.css")
        );
    }

    /// The cache's expansion reads dot entries (Tailwind v4's scanner does),
    /// names every .gitignore it meets, and walks a glob with no `**` no
    /// deeper than its segments; the watcher's expansion skips dot entries,
    /// as Vite's globSync does.
    #[test]
    fn the_caches_expansion_reads_dot_entries_and_gitignores() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        for dir in [
            root.join("src/deep/deeper"),
            root.join(".hid"),
            root.join(".git"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for file in [
            "src/A.tsx",
            "src/.B.tsx",
            "src/deep/C.tsx",
            "src/deep/deeper/D.tsx",
            "src/deep/.gitignore",
            ".hid/E.tsx",
            ".hidden.tsx",
            ".gitignore",
            ".git/F.tsx",
            "G.tsx",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        let deps = |glob: &str| CssDeps {
            dirs: vec![(root.clone(), glob.to_string())],
            ..Default::default()
        };
        let sorted = |mut v: Vec<PathBuf>| {
            v.sort();
            v.iter()
                .map(|p| p.strip_prefix(&root).unwrap().display().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sorted(css_dep_files_with(deps("**/*.tsx"), None, true)),
            [
                ".gitignore",
                ".hid/E.tsx",
                ".hidden.tsx",
                "G.tsx",
                "src/.B.tsx",
                "src/A.tsx",
                "src/deep/.gitignore",
                "src/deep/C.tsx",
                "src/deep/deeper/D.tsx",
            ]
        );
        assert_eq!(
            sorted(css_dep_files(deps("**/*.tsx"), None)),
            [
                "G.tsx",
                "src/A.tsx",
                "src/deep/C.tsx",
                "src/deep/deeper/D.tsx"
            ]
        );
        assert_eq!(
            sorted(css_dep_files_with(deps("*"), None, true)),
            [".gitignore", ".hidden.tsx", "G.tsx"]
        );
        assert_eq!(
            sorted(css_dep_files_with(deps("src/*/*.tsx"), None, true)),
            [".gitignore", "src/deep/.gitignore", "src/deep/C.tsx"]
        );
    }

    #[test]
    fn a_change_during_the_compile_leaves_its_sheet_stale() {
        let sheets = TailwindSheets::default();
        let src = source_digest("@tailwind utilities;").0;
        let started = sheets.generation();
        sheets.invalidate();
        sheets.put("/src/index.css", src, started, "a{}".into());
        assert!(sheets.get("/src/index.css", src).is_none());
    }
}

#[cfg(test)]
mod style_ext_tests {
    use super::*;

    // Vite's CSS_LANGS_RE: /\.(css|less|sass|scss|styl|stylus|pcss|postcss|sss)(?:$|\?)/.
    #[test]
    fn style_extensions_are_vites_css_langs() {
        for ext in [
            "css", "less", "sass", "scss", "styl", "stylus", "pcss", "postcss", "sss",
        ] {
            assert!(is_style_ext(ext), "{ext}");
        }
        for ext in ["js", "ts", "json", "svg", "html", "style", "ss"] {
            assert!(!is_style_ext(ext), "{ext}");
        }
        assert!(is_style_url("/src/a.pcss?inline"));
        assert!(is_style_url("/src/a.sss"));
    }
}
