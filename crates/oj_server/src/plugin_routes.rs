use super::*;

// Rollup contract: a resolveId path IS the module, an empty `load` means read
// from disk. Redirect to the normal dep URL so fs.allow/bundling/rewriting apply.
pub(crate) fn serve_resolved_from_disk(state: &Arc<ServerState>, id: &str) -> Option<Response> {
    // A pre-bundle id from `this.resolve`, at the URL importers name it by now.
    if let Some(url) = optimized_url_of(state, id) {
        return Some(Redirect::temporary(&url).into_response());
    }
    let resolved = Path::new(id);
    if !resolved.is_absolute() || !resolved.is_file() {
        return None;
    }
    // Raw AND canonical, like every other allow-root insert: `fs_gate` checks
    // the request's canonical path, so a raw-only entry for a symlinked
    // resolution (a linked package, a macOS /var tmpdir) still 403'd.
    allow_root(&state.fs_allow, package_root(resolved));
    let url = url_of(&state.root, resolved);
    Some(Redirect::temporary(&url).into_response())
}

/// A `text/javascript`, `no-cache` response.
fn js_response(body: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

/// Loads a resolved plugin id, falling back to the file on disk.
#[allow(clippy::result_large_err, reason = "the Err is the handler's response")]
async fn load_plugin_id(state: &Arc<ServerState>, id: &str) -> Result<String, Response> {
    let Some(host) = &state.plugins else {
        return Err((StatusCode::NOT_FOUND, "oj: no plugin host").into_response());
    };
    match host.load(id).await {
        Ok(Some(src)) => Ok(src),
        Ok(None) => Err(serve_resolved_from_disk(state, id).unwrap_or_else(|| {
            (StatusCode::NOT_FOUND, format!("oj: no plugin loaded {id}")).into_response()
        })),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e).into_response()),
    }
}

/// Compiles plugin-loaded source. Imports go through `pre` first, then the normal
/// specifier rewrite. A plugin virtual can import another plugin virtual: leftover
/// bare specifiers route back through the plugin, never `virtual:...` to the browser.
async fn compile_plugin_source(
    state: &Arc<ServerState>,
    source: String,
    importer: String,
    pre: impl Fn(&str) -> Option<String> + Send + 'static,
) -> Result<String, String> {
    let root = state.root.clone();
    let resolver = Arc::clone(&state.resolver);
    let fs_allow = Arc::clone(&state.fs_allow);
    let dir_cache = Arc::clone(&state.dir_cache);
    let mut compile_opts = dev_compile_opts(state);
    // StyleX compiles the loaded source under its id (its hashes derive from
    // it, and its rules are recorded there), not under the synthetic path the
    // compile below uses.
    compile_opts.stylex = None;
    // A plugin-loaded module compiles under a synthetic path: no source to tag.
    compile_opts.source_tags = None;
    let stylex_id = importer.trim_start_matches('\0').to_string();
    let st = Arc::clone(state);
    // Its bare imports reach the `pre` resolveId hooks as app source's do.
    let dep_map = state.optimized.ready().await;
    let claimed = pre_resolve_bare(state, Path::new(&importer), &source, &dep_map).await;
    let claim_state = Arc::clone(state);
    let compiled = tokio::task::spawn_blocking(move || {
        // Recorded even when the plugin passes over the module: one that
        // dropped its StyleX imports drops the rules its last load recorded.
        let (source, rules) = match crate::stylex::pre_transform(&st, &stylex_id, &source, false)? {
            Some(pre) => (pre.code, pre.rules),
            None => (source, Vec::new()),
        };
        let stylex_rules = (stylex_id, rules);
        let mut rewrite = |spec: &str| {
            // A claim wins over the pre-bundle, as in app modules; a bundle or an
            // answer oj's resolver gave maps onto its pre-bundle URL.
            if let Some(answer) = claimed.get(spec) {
                if answer.external {
                    return Some(answer.id.clone());
                }
                let optimized = &claim_state.optimized;
                let meta = optimized_file(&claim_state, &answer.id)
                    .and_then(|file| optimized.entry_by_file(file))
                    .or_else(|| answer.resolver.then(|| optimized.meta_now(spec)).flatten());
                return Some(match meta {
                    Some(meta) if !meta.needs_interop => meta.url,
                    _ => pre_resolved_url(&claim_state, &answer.id),
                });
            }
            if let Some(url) = optimized_url_of(&claim_state, spec) {
                return Some(url);
            }
            if let Some(url) = pre(spec) {
                return Some(url);
            }
            if let Some(url) = rewrite_specifier(
                &root,
                claim_state.public_dir.as_deref(),
                crate::rewrite::Importer::dir(&root),
                &resolver,
                &fs_allow,
                &dir_cache,
                spec,
                true,
            ) {
                return Some(url);
            }
            is_bare_specifier(spec).then(|| {
                format!(
                    "/@id/{}?importer={}",
                    hex_encode(spec),
                    hex_encode(&importer)
                )
            })
        };
        let source = interop_node_builtins(&source, Path::new("plugin.tsx")).unwrap_or(source);
        oj_compiler::compile_module(
            Path::new("plugin.tsx"),
            &source,
            &compile_opts,
            Some(&mut rewrite),
        )
        .map(|o| (o.code_with_inline_map(), stylex_rules))
        .map_err(|e| format!("{e}"))
    })
    .await
    .unwrap_or_else(|e| Err(format!("compile task failed: {e}")))?;
    let (code, (id, rules)) = compiled;
    crate::stylex::record_id(state, &id, &rules);
    Ok(code)
}

fn compiled_response(compiled: Result<String, String>) -> Response {
    match compiled {
        Ok(code) => js_response(code),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

pub(crate) async fn serve_plugin_resolve(state: &Arc<ServerState>, id: &str) -> Response {
    let source = match load_plugin_id(state, id).await {
        Ok(src) => src,
        Err(response) => return response,
    };
    let dep_map = state.optimized.ready().await;
    let virtual_ids = Arc::clone(&state.virtual_ids);
    let pre = move |spec: &str| {
        if virtual_ids.contains(spec) {
            return Some(format!("/@virtual/{spec}"));
        }
        dep_map
            .get(spec)
            .filter(|meta| !meta.needs_interop)
            .map(|meta| meta.url.clone())
    };
    // The importer its imports resolve from is the id as resolved, with the
    // `\0` the plugin gave it and no other (Vite's importAnalysis passes
    // `importerModule.id`).
    compiled_response(compile_plugin_source(state, source, id.to_string(), pre).await)
}

/// Vite's browser-externalized node builtin: a Proxy whose property reads warn
/// and yield undefined, skipping keys bundlers/interop helpers/devtools poke.
pub(crate) fn browser_external_stub_source(spec: &str) -> String {
    let id = serde_json::Value::String(spec.to_string());
    format!(
        "// oj: browser-externalized node builtin {id}\n\
         const __oj_ext = Object.create(new Proxy({{}}, {{\n\
         \x20 get(_, key) {{\n\
         \x20   if (typeof key === \"string\" && key !== \"__esModule\" && key !== \"__proto__\" && key !== \"constructor\" && key !== \"splice\" && key !== \"then\") {{\n\
         \x20     console.warn(`Module \"${{{id}}}\" has been externalized for browser compatibility. Cannot access \"${{{id}}}.${{key}}\" in client code. See https://vite.dev/guide/troubleshooting.html#module-externalized-for-browser-compatibility for more details.`);\n\
         \x20   }}\n\
         \x20 }}\n\
         }}));\n\
         export default __oj_ext;\n\
         export const __cjs_exports = __oj_ext;\n"
    )
}

pub(crate) fn browser_external_stub(spec: &str) -> Response {
    js_response(browser_external_stub_source(spec))
}

pub(crate) async fn serve_plugin_id(
    state: &Arc<ServerState>,
    spec: &str,
    importer: &str,
) -> Response {
    // A plugin may polyfill a node builtin, so the host gets first refusal;
    // otherwise the builtin is browser-externalized like Vite.
    let Some(host) = &state.plugins else {
        if is_node_builtin(spec) {
            return browser_external_stub(spec);
        }
        return (StatusCode::NOT_FOUND, "oj: no plugin host").into_response();
    };
    let id = match host.resolve_id(spec, importer).await {
        Ok(Some(id)) => id,
        Ok(None) => return serve_unclaimed_id(state, spec, importer),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    // An id that names a plain app file goes through the normal module
    // pipeline, as any Vite url naming a real file does: that path still asks
    // plugin `load` before the fs read and runs the transform hooks, and it
    // registers the file with the watcher and the module graph, which this
    // route does neither of (an edit to the file never produced an HMR
    // update). Queries keep their plugin-pipeline intent handling, and
    // dependencies keep the per-dep load gating of the normal path untouched.
    if !id.contains('?')
        && !Path::new(&id)
            .components()
            .any(|c| c.as_os_str() == "node_modules")
    {
        if let Some(response) = serve_resolved_from_disk(state, &id) {
            return response;
        }
    }
    let source = match load_plugin_id(state, &id).await {
        Ok(src) => src,
        Err(response) => return response,
    };
    compiled_response(compile_plugin_source(state, source, id, |_| None).await)
}

/// No plugin's resolveId claimed `spec`.
fn serve_unclaimed_id(state: &Arc<ServerState>, spec: &str, importer: &str) -> Response {
    // The plugin's resolveId declined a relative/absolute import:
    // resolve it against the importer like the native path would.
    if !is_bare_specifier(spec) {
        let (base, query) = spec.split_once('?').unwrap_or((spec, ""));
        let dir = Path::new(importer)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| state.root.clone());
        if let Ok(abs) = state.resolver.resolve(&dir, base) {
            if abs.is_file() {
                allow_root(&state.fs_allow, package_root(&abs));
                let mut url = url_of(&state.root, &abs);
                if !query.is_empty() {
                    url.push('?');
                    url.push_str(query);
                }
                return Redirect::temporary(&url).into_response();
            }
        }
    }
    if is_node_builtin(spec) {
        return browser_external_stub(spec);
    }
    // No plugin claimed the deferred bare id: Vite's "Failed to resolve
    // import" (500 + overlay naming the import site), not a bare 404.
    if is_bare_specifier(spec) && !importer.is_empty() {
        let importer_file = Path::new(importer);
        let source = std::fs::read_to_string(importer_file).unwrap_or_default();
        let err = unresolved_import_error(&state.root, importer_file, &source, spec);
        send_error(state, &err);
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("oj: {err}")).into_response();
    }
    (
        StatusCode::NOT_FOUND,
        format!("oj: no plugin resolved {spec}"),
    )
        .into_response()
}

pub(crate) async fn serve_plugin_load_fallback(
    state: &Arc<ServerState>,
    uri: &Uri,
) -> Option<Response> {
    let host = state.plugins.as_ref()?;
    let spec = uri.path().to_string();
    let id = match host.resolve_id(&spec, "").await {
        Ok(Some(id)) => id,
        _ => return None,
    };
    let source = match host.load(&id).await {
        Ok(Some(src)) => src,
        _ => return None,
    };
    let id_path = id.split('?').next().unwrap_or(&id);
    let is_css = Path::new(id_path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_style_ext);
    if is_css {
        let url = id_path.to_string();
        let body = format!(
            "import {{ createHotContext as __oj_hot, updateStyle as __oj_updateStyle }} from {client:?};\n\
             import.meta.hot = __oj_hot({url:?});\n\
             __oj_updateStyle({url:?}, {css});\n\
             export default void 0;\n\
             import.meta.hot.accept(() => {{}});\n",
            css = serde_json::Value::String(source),
            client = state.oj_paths.client,
        );
        return Some(js_response(body));
    }
    compile_plugin_source(state, source, id, |_| None)
        .await
        .ok()
        .map(js_response)
}

pub(crate) fn is_bare_specifier(spec: &str) -> bool {
    !spec.starts_with('.') && !spec.starts_with('/') && !spec.contains("://")
}

// lingui macro entrypoints are normally compiled by @lingui/swc-plugin, which
// oj cannot run; oj serves a runtime identity shim instead.
pub(crate) fn is_lingui_macro_specifier(spec: &str) -> bool {
    matches!(
        spec,
        "@lingui/macro" | "@lingui/core/macro" | "@lingui/react/macro"
    )
}

pub(crate) fn is_cjs_dep_file(memo: &Mutex<HashMap<PathBuf, bool>>, path: &Path) -> bool {
    if let Some(&v) = memo.lock().unwrap().get(path) {
        return v;
    }
    // Only JS files can be CJS: a css/json/asset dep has no ESM syntax either,
    // but routing it to CJS interop would serve raw CSS as JS.
    let is_js = matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("js" | "cjs" | "jsx")
    );
    let v = is_js
        && match std::fs::read_to_string(path) {
            // A file that does not parse (JSX in a `.js`) is not known to
            // be CommonJS: flagging it would have its importers import a
            // `default` its pre-bundle may not have.
            Ok(src) => oj_compiler::cjs::is_commonjs_source(&src),
            Err(_) => false,
        };
    memo.lock().unwrap().insert(path.to_path_buf(), v);
    v
}

/// What decides how Node reads an importing file, for the interop of its
/// imports of CommonJS deps (see [`importer_format`]).
pub(crate) struct ImporterFormats {
    /// Vite's `legacy.inconsistentCjsInterop`: no importer is in Node mode.
    /// Set again when the config is reread after the plugin host boots.
    legacy: std::sync::atomic::AtomicBool,
    /// Each package.json read so far.
    manifests: Mutex<HashMap<PathBuf, (ManifestStamp, ManifestType)>>,
    /// The format each served module was last compiled under, by url: a
    /// compile the memory cache holds is stale once it differs.
    compiled: Mutex<HashMap<String, oj_compiler::interop::ImporterFormat>>,
}

/// A package.json's modification time and size when it was read.
type ManifestStamp = (Option<std::time::SystemTime>, u64);
/// What a package.json said: None for one Vite cannot load, else its `type`.
type ManifestType = Option<Option<String>>;

impl ImporterFormats {
    pub(crate) fn new(legacy: bool) -> Self {
        Self {
            legacy: std::sync::atomic::AtomicBool::new(legacy),
            manifests: Mutex::default(),
            compiled: Mutex::default(),
        }
    }

    /// Sets `legacy.inconsistentCjsInterop` from a reread config.
    pub(crate) fn set_legacy(&self, legacy: bool) {
        self.legacy
            .store(legacy, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records the format `url` is being compiled under.
    pub(crate) fn compiled(&self, url: &str, format: oj_compiler::interop::ImporterFormat) {
        self.compiled
            .lock()
            .unwrap()
            .insert(url.to_string(), format);
    }

    /// Whether `url`'s last compile was under the format its module `id`
    /// (the file with the url's query, its hook id) has now.
    pub(crate) fn current(&self, url: &str, id: &str) -> bool {
        let last = self.compiled.lock().unwrap().get(url).copied();
        last.is_none_or(|last| last == importer_format(self, id))
    }
}

/// How Node reads the module `id` (a file path, with the query it was
/// requested under), for the interop of its imports of CommonJS deps:
/// Vite's `isFilePathESM` and `isFilePathFormatExplicit` (utils.ts), by the
/// extension the id ends with, else by the `type` of the nearest
/// package.json Vite can load (`findNearestPackageData`); neither under
/// `legacy.inconsistentCjsInterop` (importAnalysis.ts, `isNodeMode` and
/// `isNodeModeForDynamicImport`). An id starting with `\0` is an ES module,
/// one that is no absolute path is not.
///
/// Each call walks up from the file's directory with one stat per directory
/// as far as the nearest package.json Vite loads, and reads one only when
/// its stamp moved, so one created, deleted or changed while the server runs
/// counts from the next request, ahead of the watcher's word. Vite's watcher
/// drops a changed or deleted one from its package cache.
pub(crate) fn importer_format(
    formats: &ImporterFormats,
    id: &str,
) -> oj_compiler::interop::ImporterFormat {
    use oj_compiler::interop::ImporterFormat;
    let none = ImporterFormat {
        esm: false,
        explicit: false,
    };
    if formats.legacy.load(std::sync::atomic::Ordering::Relaxed) {
        return none;
    }
    // Vite tests the whole id, so a query hides the extension.
    if id.ends_with(".mjs") || id.ends_with(".mts") {
        return ImporterFormat::ESM;
    }
    if id.ends_with(".cjs") || id.ends_with(".cts") {
        return ImporterFormat {
            esm: false,
            explicit: true,
        };
    }
    if id.starts_with('\0') {
        return ImporterFormat::ESM;
    }
    let file = Path::new(id.split('?').next().unwrap_or(id));
    let Some(dir) = file.parent().filter(|_| file.is_absolute()) else {
        return none;
    };
    for dir in dir.ancestors() {
        let manifest = dir.join("package.json");
        let Ok(meta) = std::fs::metadata(&manifest) else {
            continue;
        };
        let stamp: ManifestStamp = (meta.modified().ok(), meta.len());
        // Read under the one lock, with no copy of what the manifest said.
        let mut manifests = formats.manifests.lock().unwrap();
        let read = matches!(manifests.get(&manifest), Some((at, _)) if *at == stamp);
        if !read {
            let kind = oj_config::manifest_type(&manifest);
            manifests.insert(manifest.clone(), (stamp, kind));
        }
        // One Vite cannot load is passed over for the next one up.
        let Some(kind) = &manifests[&manifest].1 else {
            continue;
        };
        return ImporterFormat {
            esm: kind.as_deref() == Some("module"),
            explicit: matches!(kind.as_deref(), Some("module" | "commonjs")),
        };
    }
    none
}

pub(crate) fn warn_lingui_macro_shim_once() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        eprintln!(
            "oj: @lingui/*/macro is served by a runtime identity shim (i18n renders \
             source strings, no catalog lookup). oj cannot run @lingui/swc-plugin, \
             which is what normally compiles these macros."
        );
    });
}

#[cfg(test)]
mod importer_format_tests {
    use super::*;
    use oj_compiler::interop::ImporterFormat;

    const NONE: ImporterFormat = ImporterFormat {
        esm: false,
        explicit: false,
    };
    const CJS: ImporterFormat = ImporterFormat {
        esm: false,
        explicit: true,
    };

    #[test]
    fn the_extension_then_the_nearest_loadable_package_json_decide() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        write("package.json", r#"{"type":"module"}"#);
        write("cjs/package.json", r#"{"type":"commonjs"}"#);
        write("plain/package.json", r#"{"name":"plain"}"#);
        // Not a manifest to Vite: passed over for the one above.
        write("broken/package.json", "");
        write("null/package.json", "null");
        let formats = ImporterFormats::new(false);
        let of = |rel: &str| importer_format(&formats, &root.join(rel).to_string_lossy());
        assert_eq!(of("src/a.js"), ImporterFormat::ESM);
        assert_eq!(of("src/deep/er/a.tsx"), ImporterFormat::ESM, "walks up");
        assert_eq!(of("cjs/a.js"), CJS);
        assert_eq!(of("plain/a.js"), NONE);
        assert_eq!(of("broken/a.js"), ImporterFormat::ESM);
        assert_eq!(of("null/a.js"), ImporterFormat::ESM);
        // The extension wins over the package.
        assert_eq!(of("plain/a.mjs"), ImporterFormat::ESM);
        assert_eq!(of("plain/a.mts"), ImporterFormat::ESM);
        assert_eq!(of("src/a.cjs"), CJS);
        assert_eq!(of("src/a.cts"), CJS);
        // Vite tests the id with its query, which hides the extension.
        assert_eq!(of("plain/a.mjs?raw"), NONE);
        assert_eq!(of("src/a.cjs?worker"), ImporterFormat::ESM);
        // A virtual id is an ES module; a relative one is not.
        assert_eq!(
            importer_format(&formats, "\0virtual:x"),
            ImporterFormat::ESM
        );
        assert_eq!(importer_format(&formats, "relative/a.js"), NONE);
        // legacy.inconsistentCjsInterop: nothing is.
        let legacy = ImporterFormats::new(true);
        for rel in ["src/a.js", "src/a.mjs", "cjs/a.js"] {
            assert_eq!(
                importer_format(&legacy, &root.join(rel).to_string_lossy()),
                NONE,
                "{rel}"
            );
        }
    }

    /// A manifest created, changed or deleted counts from the next call,
    /// with no word from a watcher.
    #[test]
    fn a_manifest_that_comes_changes_or_goes_counts_from_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let formats = ImporterFormats::new(false);
        // Whatever the directory above the temp dir says.
        let outside = importer_format(&formats, &root.join("a.js").to_string_lossy());
        let id = root.join("src/a.js").to_string_lossy().into_owned();
        std::fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        assert_eq!(importer_format(&formats, &id), ImporterFormat::ESM);
        // Changed: its size differs, whatever the clock's grain.
        std::fs::write(root.join("package.json"), r#"{"type":"commonjs"}"#).unwrap();
        assert_eq!(importer_format(&formats, &id), CJS);
        // Created nearer: the nearest decides.
        std::fs::write(root.join("src/package.json"), r#"{"type":"module"}"#).unwrap();
        assert_eq!(importer_format(&formats, &id), ImporterFormat::ESM);
        // Gone, both: the walk finds nothing of its own.
        std::fs::remove_file(root.join("src/package.json")).unwrap();
        std::fs::remove_file(root.join("package.json")).unwrap();
        assert_eq!(importer_format(&formats, &id), outside);
    }

    /// The provisional verdict for a dep read at serve time: CommonJS only
    /// when the file parses and has no module syntax.
    #[test]
    fn a_dep_file_that_does_not_parse_is_not_taken_for_commonjs() {
        let dir = tempfile::tempdir().unwrap();
        let memo = Mutex::new(HashMap::new());
        let verdict = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            is_cjs_dep_file(&memo, &path)
        };
        assert!(verdict("cjs.js", "module.exports = { a: 1 };\n"));
        assert!(!verdict("esm.js", "export const a = 1;\n"));
        assert!(!verdict(
            "jsx.js",
            "import React from \"react\";\nexport const A = () => <p />;\n"
        ));
        assert!(!verdict(
            "flow.js",
            "// @flow\nexport function f(a: number): number { return a; }\n"
        ));
        assert!(!verdict("style.css", "a { color: red }\n"));
    }
}
