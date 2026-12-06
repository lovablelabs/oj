use super::*;
use oj_compiler::interop::{InteropKind, InteropTarget};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashSet;
use std::time::SystemTime;

/// A file's mtime and size: the warm-path key into `mtime_keys`.
type FileStamp = (SystemTime, u64);

/// A module with its memory cache key (all zero for one served uncached).
pub(crate) type Compiled = (oj_cache::ModuleKey, Arc<CachedModule>);

pub(crate) async fn ensure_module(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
) -> Result<Compiled, String> {
    ensure_module_from(state, file, url, None).await
}

/// `preloaded`: source a plugin `load` already produced for a module with no
/// file of its own (an html-proxy inline script); `file` then only names its
/// language and the directory its imports resolve from.
pub(crate) async fn ensure_module_from(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
    preloaded: Option<String>,
) -> Result<Compiled, String> {
    ensure_module_as(state, file, url, preloaded, None).await
}

/// [`ensure_module_from`] with the id plugin transforms see given outright
/// (else `file` plus `url`'s query): an html-proxy style compiles as a `.css`
/// beside its page, while plugins see Vite's id for it.
pub(crate) async fn ensure_module_as(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
    preloaded: Option<String>,
    transform_id: Option<&str>,
) -> Result<Compiled, String> {
    let ext = file.extension().and_then(|e| e.to_str());
    let react_svg = ext == Some("svg")
        && url
            .split_once('?')
            .is_some_and(|(_, q)| q.split('&').any(|kv| kv == "react"));
    let is_svelte = ext == Some("svelte");
    let is_stylesheet = ext.is_some_and(is_style_ext);
    // A plain `.svg` a load or transform plugin may componentize (svgr):
    // route it through the plugin hooks; unmatched svg falls back to a URL
    // asset.
    let svgr_candidate = !react_svg
        && ext == Some("svg")
        && state.svg_may_be_componentized(file)
        && query_asset_kind(url.split_once('?').map(|(_, q)| q)).is_none();

    // An asset import is its url module, unless a plugin's `load` claims the
    // id (an image under a `?w=` query for an image plugin): Vite's plugin
    // container asks every `load` before vite:asset's answers with the url,
    // so the plugin's module wins when it returns one. The read below is
    // the plugin's alone: an asset's bytes are no source.
    // The id the plugin hooks see, once for every hook of this request.
    let hook = hook_id(file, url);
    let asset = !react_svg && !svgr_candidate && is_asset_path(&state.root, file);
    if asset && !plugin_claims_asset(state, &hook, url) {
        return Ok(register_uncached(
            state,
            url,
            url_asset_module(state, file, url)?,
        ));
    }

    let stamp = match preloaded {
        Some(_) => None,
        None => file_stamp(file).await,
    };
    let track = serves_tracked(state, file, preloaded.is_some());
    if let Some(hit) = warm_hit(state, &hook, url, stamp) {
        // The cache serves the bytes its last load read (same stat).
        if track && !state.content.served_again(file) {
            if let Some(hash) = crate::file_content_hash(file) {
                state.content.served(file, hash);
            }
        }
        return Ok(hit);
    }

    let is_dep = is_dep_module(url, file);
    let (source, from_disk) = match preloaded {
        Some(source) => (source, false),
        None if asset => match plugin_load(state, file, &hook, url, is_dep).await? {
            Some(source) => (source, false),
            None => {
                return Ok(register_uncached(
                    state,
                    url,
                    url_asset_module(state, file, url)?,
                ))
            }
        },
        None => load_source(state, file, &hook, url, is_dep).await?,
    };
    // The svg's own bytes, for the URL module a declined candidate falls
    // back to (its inlining reads nothing then); a plugin's `load` output
    // is not the file.
    let disk_svg = (svgr_candidate && from_disk).then(|| source.clone());
    if track {
        state
            .content
            .served(file, crate::bytes_hash(source.as_bytes()));
    }
    record_glob_importer(state, file, url, &source);
    let transform_id = transform_id.unwrap_or(&hook);
    if ext == Some("css") && is_tailwind_css(&source) {
        let pre =
            plugin_transform_phase(state, file, transform_id, source, is_dep, Some("pre")).await?;
        let (css, imported) = compile_tailwind(state, file, url, &pre.code).await?;
        // Vite's dev css rewrites a sheet's urls to served paths, so the
        // `<style>` the JS wrapper injects resolves them from any page.
        let dir = file.parent().unwrap_or(Path::new("/"));
        let css = crate::style_file::rewrite_relative_urls(&css, dir, |f| url_of(&state.root, f));
        let (css, assets) = rewrite_sheet_urls(state, file, "client", &css)?;
        let normal =
            plugin_transform_phase(state, file, transform_id, css, is_dep, Some("normal")).await?;
        let module = CachedModule {
            is_boundary: true,
            kind: "css".into(),
            imports: css_dep_imports(state, file, &[imported, assets].concat()),
            watch_files: [pre.watch_files, normal.watch_files].concat(),
            ..code_module(normal.code)
        };
        return Ok(register_uncached(state, url, module));
    }

    let is_server = is_server_module(file) && !is_dep;
    let imports_stamp = imports_stamp_known(state, url);
    // The source is hashed once: the re-key after the compile (below) derives
    // its key from the same hash.
    let source_hash = oj_cache::source_hash(source.as_bytes());
    let CompileKey {
        key,
        class_field_semantics,
        verbatim_module_syntax,
        importer_format,
        invalidated,
    } = compile_key(
        state,
        file,
        url,
        &hook,
        &source_hash,
        is_server,
        stamp,
        imports_stamp,
        None,
    );

    if let Some(module) = memory_hit(state, url, &key) {
        return Ok((key, module));
    }

    let lock = {
        let mut locks = state.compile_locks.lock().unwrap();
        Arc::clone(locks.entry(url.to_string()).or_default())
    };
    let _guard = lock.lock().await;

    if let Some(module) = memory_hit(state, url, &key) {
        return Ok((key, module));
    }
    // The persistent cache, with the oj store on: an entry of an earlier
    // process (a restart, another worktree, the remote substituter), served
    // without a compile when it passes the same checks a memory entry would.
    // Not an app module where a plugin collects state from transforms: the
    // transform a hit skips is state it never sees (see `collector_plugins`).
    // Nor a module hard-invalidated by an edit this session: its key carries
    // the process's invalidation counter, which no other session computes,
    // so persisting it would only fill the store with entries nobody hits.
    let session_only =
        |stamped: bool| stamped || invalidated || (!is_dep && state.collector_plugins);
    let mut verify_against: Option<Arc<CachedModule>> = None;
    if state.persistent_cache && !session_only(false) {
        let disk_key = state.cache.disk_key(&key);
        // Entry reads, trace re-digests and glob listings are disk work:
        // off the async workers, which keep answering other requests.
        let local = {
            let (st, dk) = (Arc::clone(state), disk_key.clone());
            tokio::task::spawn_blocking(move || persistent_hit(&st, &dk, is_dep, imports_stamp))
                .await
                .ok()
                .flatten()
        };
        let hit = match local {
            Some(module) => Some(module),
            // A stamped key is this session's alone (never persisted, by
            // anyone): nothing to ask a substituter for.
            None if imports_stamp == 0 => remote_hit(state, &disk_key, is_dep, imports_stamp).await,
            None => None,
        };
        if let Some(module) = hit {
            if state.verify_hits {
                // `oj store verify`: recompile this hit anyway and compare
                // below. A divergence means a plugin produced different
                // output from identical keyed-and-traced inputs, impurity
                // the key cannot see, and is reported by module instead of
                // poisoning caches silently.
                state.verification.lock().unwrap().checked += 1;
                verify_against = Some(Arc::clone(&module));
            } else {
                memory_put(state, url, &key, &module);
                register_in_graph(state, url, &module);
                replay_module_parsed(state, file, &key, is_dep, is_server).await;
                note_restored_base(state, file, url, is_dep, is_server);
                return Ok((key, module));
            }
        }
    }

    if is_server {
        let code = server_fn_stub(&oj_compiler::exports(&source, file), url);
        let mut module = code_module(code);
        // Vite's StyleX pass (`enforce: 'pre'`) runs before the server-fn
        // rewrite, so the stub keeps the module's rules, which its SSR compile
        // records under the same id.
        if let Some(pre) = crate::stylex::pre_transform(state, &hook, &source)? {
            module.stylex_rules = pre.rules;
        }
        let module = Arc::new(module);
        store_module(state, url, &key, &module, session_only(imports_stamp > 0));
        return Ok((key, module));
    }

    // The StyleX plugin is `enforce: 'pre'`: it compiles the module's own
    // source, ahead of the app's transforms and oj's CJS-interop rewrite (off
    // the async workers: a large module's compile is real work).
    //
    // A compile, then: glob rows key the entry on what the patterns match
    // today (listed here, after the hit checks, so a hit lists nothing), and
    // the clock marks when the inputs were read. A side file saved while the
    // transform ran is digested as it is now, next to output built from what
    // it was: such an entry is this session's alone.
    let glob_rows = if state.persistent_cache {
        glob_trace_rows(state, file, &source)
    } else {
        Vec::new()
    };
    let compile_started = std::time::SystemTime::now();
    let mut trace_unsettled = false;
    let (source, stylex_map, stylex_rules) = match &state.stylex {
        Some(plugin) if plugin.handles(transform_id, &source) => {
            let (st, id) = (Arc::clone(state), transform_id.to_string());
            let pre = tokio::task::spawn_blocking(move || {
                crate::stylex::pre_transform(&st, &id, &source).map(|pre| {
                    pre.unwrap_or_else(|| crate::stylex::PreTransformed::unchanged(source))
                })
            })
            .await
            .map_err(|e| format!("StyleX compile task failed: {e}"))??;
            (pre.code, pre.map, Some(pre.rules))
        }
        _ => (source, None, None),
    };
    // A stylesheet's "pre" plugins see its source; its "normal" ones the CSS
    // vite:css makes of it, and its "post" ones what vite:css-post serves
    // (css_serve). Any other module goes through the whole chain.
    let phase = |slot| is_stylesheet.then_some(slot);
    replay_base_transform(state, file, transform_id, is_dep).await;
    let mut transformed =
        plugin_transform_phase(state, file, transform_id, source, is_dep, phase("pre")).await?;
    if let Some(map) = stylex_map {
        transformed.maps.insert(0, map);
    }
    let mut css = CssState::default();
    // PostCSS parses a SugarSS sheet itself: its module names hash that text.
    if sidecar::is_sugarss(url) {
        css.scope_source = Some(transformed.code.clone());
    }
    let source = if is_preprocessor(url) {
        preprocess_less_stylus(state, url, transformed.code).await?
    } else {
        transformed.code
    };
    let source = if is_stylesheet {
        let compiled = css_prepass(state, file, url, source, &mut css).await?;
        // Vite's url replacer runs in vite:css, before the "normal" slot.
        let (compiled, assets) = rewrite_sheet_urls(state, file, "client", &compiled)?;
        css.deps.extend(assets);
        let normal =
            plugin_transform_phase(state, file, transform_id, compiled, is_dep, phase("normal"))
                .await?;
        transformed.watch_files.extend(normal.watch_files);
        transformed.read_files.extend(normal.read_files);
        transformed.read_dirs.extend(normal.read_dirs);
        normal.code
    } else {
        source
    };

    // A `?react` import a plugin's `load` already componentized (vite-plugin-svgr's
    // default `include` is `**/*.svg?react`) is its code; only markup takes
    // oj's own svgr.
    let source = if react_svg && svgr::is_svg_markup(&source) {
        svgr::svg_to_component(&source)
    } else {
        source
    };
    // An svg candidate still markup after the plugin hooks was not claimed
    // (vite-plugin-svgr's filter did not match it, or the load hook was
    // another plugin's): it is the URL asset it is under Vite. Stored under
    // the compile key like any module, so the next request for the unchanged
    // file is the warm path (one stat), not the hooks again.
    let svgr_componentized = svgr_candidate && !svgr::is_svg_markup(&source);
    if svgr_candidate && !svgr_componentized {
        let module = Arc::new(url_asset_module_with(
            state,
            file,
            url,
            disk_svg.as_deref().map(str::as_bytes),
        )?);
        store_module(state, url, &key, &module, session_only(imports_stamp > 0));
        return Ok((key, module));
    }
    let source = if is_svelte {
        run_svelte_engine(state, url, &source)
            .await
            .map_err(|e| format!("svelte compile error for {url}: {e}"))?
    } else {
        source
    };

    let compile_file = if react_svg || svgr_componentized {
        file.with_extension("svg.tsx")
    } else if is_svelte {
        file.with_extension("svelte.js")
    } else if matches!(kind_of_ext(ext), CompileKind::Script)
        && oxc_span::SourceType::from_path(file).is_err()
    {
        // A plugin made a script of a file whose extension names no
        // language (`.mdx`, `.jpg?w=72`): compiled as the JavaScript Vite's
        // chain would hand on (vite:esbuild transforms `[jt]sx?` alone), by
        // a path that keeps the real name for messages and source maps.
        PathBuf::from(format!("{}.js", file.display()))
    } else {
        file.to_path_buf()
    };
    let kind = kind_of_ext(ext);
    let (dep_map, pre_resolved, unresolved_bare) = match kind {
        CompileKind::Script => {
            let dep_map = state.optimized.ready().await;
            let pre_resolved = pre_resolve_bare(state, file, &source, &dep_map).await;
            let unresolved = if is_dep || is_server {
                HashSet::new()
            } else {
                unresolved_bare(state, file, &source, &pre_resolved).await
            };
            (dep_map, pre_resolved, unresolved)
        }
        _ => (
            Arc::new(optimize::DepMap::new()),
            HashMap::new(),
            HashSet::new(),
        ),
    };
    let job = CompileJob {
        state: Arc::clone(state),
        kind,
        file: compile_file,
        importer_abs: file.to_string_lossy().into_owned(),
        dir: file.parent().map(Path::to_path_buf).unwrap_or_default(),
        url: url.to_string(),
        source,
        is_dep,
        is_server,
        is_svelte,
        class_field_semantics,
        verbatim_module_syntax,
        importer_format,
        css,
        plugin_maps: transformed
            .maps
            .into_iter()
            .map(|map| served_map_sources(&state.root, map))
            .collect(),
        dep_map,
        pre_resolved,
        unresolved_bare,
    };
    let compiled = tokio::task::spawn_blocking(move || job.run()).await;

    let module = match compiled {
        Ok(Ok(mut module)) => {
            module.watch_files = transformed.watch_files;
            if let Some(rules) = stylex_rules {
                module.stylex_rules = rules;
            }
            // Constructive trace: digest every side file the plugin read, so
            // a warm hit can prove those inputs unchanged. The module's own
            // source is already in the key; host scratch is oj's machinery.
            // Nothing is persisted without the store: no rows, no digests.
            // The compile's own rows (a sheet's inlined files) come first.
            if state.persistent_cache {
                let own = file.to_string_lossy();
                let scratch = oj_cache::cache_base(&state.root);
                let plugin_rows: Vec<oj_cache::TraceRow> = transformed
                    .read_files
                    .iter()
                    .filter(|p| p.as_str() != own && !Path::new(p.as_str()).starts_with(&scratch))
                    // A file the plugin looked for and did not find is an input
                    // too (it took a fallback): its row has no digest, and a
                    // warm hit that finds the file is a miss.
                    .map(|p| {
                        trace_unsettled |= modified_since(Path::new(p), compile_started);
                        oj_cache::TraceRow {
                            id: p.clone(),
                            digest: std::fs::read(p)
                                .map(|bytes| blake3::hash(&bytes).to_hex().to_string())
                                .unwrap_or_default(),
                        }
                    })
                    .collect();
                module.trace.extend(plugin_rows);
                // A directory a hook listed: its row digests the names in
                // it, so a file added or removed under it is a miss.
                module.trace.extend(
                    transformed
                        .read_dirs
                        .iter()
                        .filter(|p| !Path::new(p.as_str()).starts_with(&scratch))
                        .map(|p| {
                            trace_unsettled |= modified_since(Path::new(p), compile_started);
                            oj_cache::TraceRow {
                                id: format!("dir:{p}"),
                                digest: dir_listing_digest(Path::new(p)),
                            }
                        }),
                );
                module.trace.extend(glob_rows);
            }
            // A sheet's rows (the files it inlined) were digested by the
            // compile: one saved while it ran is this session's alone too.
            if module.kind == "css" {
                trace_unsettled |= module.trace.iter().any(|row| {
                    let path = row.id.strip_prefix("dir:").unwrap_or(&row.id);
                    modified_since(Path::new(path), compile_started)
                });
            }
            // A transform that read or listed hundreds of files (a scanner
            // over the whole tree, or a bystander charged with a concurrent
            // scanner's reads, which the engine's window cannot tell apart)
            // would cost a warm hit as much as the compile and swell the
            // store: such an entry stays in memory.
            if module.trace.len() > TRACE_ROWS_MAX {
                trace_unsettled = true;
            }
            Arc::new(module)
        }
        Ok(Err(err)) => {
            if is_unresolved_import_error(&err) {
                let clean = url.split('?').next().unwrap_or(url).to_string();
                state.resolve_failed.lock().unwrap().insert(clean);
                // Vite clears the importer's isSelfAccepting here (#9534) so the update
                // a later `create` triggers climbs to a boundary the page did load.
                state
                    .graph
                    .lock()
                    .unwrap()
                    .set_self_accepting(Path::new(graph_url(url)), false);
            }
            return Err(err);
        }
        Err(join_err) => return Err(format!("compiler task failed: {join_err}")),
    };
    // The compile stamped its imports with the graph's stamps of now; a
    // module served for the first time keyed on none (no edges yet). Store it
    // under the stamps it bakes in: the key the next request computes once
    // the edges exist, so it is a hit rather than a second compile. A dep's
    // imports are other deps, which are never stamped, so a dep is never
    // re-keyed.
    let baked = imports_stamp_of(state, &module.imports);
    let (key, stamped) = if !is_dep && baked != imports_stamp {
        let rekeyed = compile_key(
            state,
            file,
            url,
            &hook,
            &source_hash,
            is_server,
            stamp,
            baked,
            Some(&CompileKey {
                key,
                class_field_semantics,
                verbatim_module_syntax,
                importer_format,
                invalidated,
            }),
        )
        .key;
        (rekeyed, baked > 0)
    } else {
        (key, imports_stamp > 0)
    };
    // A hit that recompiled differently from identical inputs: the fresh
    // output is served, the entry on disk stands (it is what every other
    // session serves; the divergence is the finding), and nothing of this
    // compile is persisted or pushed under the key.
    let mut diverged = false;
    if let Some(prev) = &verify_against {
        if let Some(detail) = crate::store_verify::differences(prev, &module) {
            diverged = true;
            let plugins = match &state.plugins {
                Some(host) => host.plugin_names().await,
                None => Vec::new(),
            };
            eprintln!(
                "oj: store verify: {url} recompiled differently from identical inputs ({detail}); \
a plugin is impure (reads env, network or time the key cannot see). Serving the fresh output."
            );
            state
                .verification
                .lock()
                .unwrap()
                .record(url, detail, plugins);
        }
    }
    store_module(
        state,
        url,
        &key,
        &module,
        session_only(stamped) || trace_unsettled || diverged,
    );
    if state.plugins_use_module_parsed && !is_dep && !is_server {
        state.parsed_fired.lock().unwrap().insert(key);
    }
    state
        .resolve_failed
        .lock()
        .unwrap()
        .remove(url.split('?').next().unwrap_or(url));
    Ok((key, module))
}

/// How a file's extension compiles: JSON and stylesheets as themselves,
/// anything else as a script (what a plugin's output for any other
/// extension is).
fn kind_of_ext(ext: Option<&str>) -> CompileKind {
    match ext {
        Some("json") => CompileKind::Json,
        Some(e) if is_style_ext(e) => CompileKind::Css,
        _ => CompileKind::Script,
    }
}

/// Whether a plugin's `load` claims an asset import (see [`plugin_claims`]):
/// one under a query oj does not know (`?w=72&format=webp`), which only a
/// plugin can answer, when a `load` could take it; or a plain one whose id a
/// `load` filter names outright. A plain asset import no filter names stays
/// oj's url module without a round trip to the host, where Vite offers it
/// to every `load`: a function-form `load` that answers `null` for every
/// image would otherwise cost an RPC per image on every page load, since a
/// url module is not cached.
fn plugin_claims_asset(state: &ServerState, hook: &str, url: &str) -> bool {
    if !state.plugins_have_load {
        return false;
    }
    let Some(host) = state.plugins.as_ref() else {
        return false;
    };
    let queried = url.split_once('?').is_some_and(|(_, q)| !q.is_empty());
    if queried {
        host.hook_wants_load(hook)
    } else {
        host.hook_names_module(hook)
    }
}

/// A module with just `code`; every other field empty.
fn code_module(code: String) -> CachedModule {
    CachedModule {
        is_boundary: false,
        hot: None,
        kind: String::new(),
        code,
        map_json: None,
        imports: Vec::new(),
        require_map: Vec::new(),
        css_exports: Vec::new(),
        fs_allow: Vec::new(),
        watch_files: Vec::new(),
        import_bindings: Vec::new(),
        stylex_rules: Vec::new(),
        trace: Vec::new(),
    }
}

/// `export default "<url>"`: how a non-compiled asset import is served, its
/// URL as Vite's dev fileToDevUrl names it.
fn url_asset_module(state: &ServerState, file: &Path, url: &str) -> Result<CachedModule, String> {
    url_asset_module_with(state, file, url, None)
}

/// [`url_asset_module`] with the file's bytes when they were read already.
fn url_asset_module_with(
    state: &ServerState,
    file: &Path,
    url: &str,
    content: Option<&[u8]>,
) -> Result<CachedModule, String> {
    let named = state
        .asset_urls
        .file_url_with("client", file, url, content)?;
    Ok(code_module(format!(
        "export default {};\n",
        serde_json::Value::String(encode_uri_path(&named))
    )))
}

fn register_uncached(state: &ServerState, url: &str, module: CachedModule) -> Compiled {
    let module = Arc::new(module);
    register_in_graph(state, url, &module);
    ([0; 32], module)
}

fn memory_hit(
    state: &ServerState,
    url: &str,
    key: &oj_cache::ModuleKey,
) -> Option<Arc<CachedModule>> {
    let module = memory_get(state, url, key)?;
    register_in_graph(state, url, &module);
    Some(module)
}

/// `session_only`: the entry is this session's alone (its key carries HMR
/// import stamps, which a later session starts over; or a plugin collects
/// state from app transforms), so it is kept in memory and never persisted.
fn store_module(
    state: &ServerState,
    url: &str,
    key: &oj_cache::ModuleKey,
    module: &Arc<CachedModule>,
    session_only: bool,
) {
    // A sheet that may have inlined a file it names (a small svg; any file
    // under `?inline`, a JSON one included) embeds its content as it is now:
    // kept in memory, recompiled when one changes, never persisted. A `t=`
    // stamp is 0 after a restart, so a sheet with only asset URLs persists.
    let inlines_assets =
        module.kind == "css" && !module.imports.is_empty() && module.code.contains("data:");
    if state.persistent_cache && !session_only && !inlines_assets {
        // Counted before the send: the writer decrements after the write, so
        // a flush that reads zero knows the entry is on disk.
        state
            .pending_writes
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if state
            .cache_writes
            .try_send((
                state.cache.disk_key(key),
                url.to_string(),
                Arc::clone(module),
            ))
            .is_err()
        {
            state
                .pending_writes
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
    memory_put(state, url, key, module);
    register_in_graph(state, url, module);
}

/// Whether `file` was written at or after `since`: a side file a transform
/// read with an mtime no older than the compile may have been read before
/// that write. A file that is not there was not written.
/// Whether `file` may have changed at or after `since`. An mtime is only as
/// fine as its filesystem: on a mount that keeps whole seconds (some
/// network and overlay mounts, FAT) a write just after `since` is stamped
/// below it. Such a stamp has no sub-second part, and one within the two
/// seconds before `since` then counts as racy, as git treats an index entry
/// stamped in the commit's second; a stamp with nanoseconds compares
/// exactly, so a fresh checkout (every file written moments before the
/// first boot) persists as it should.
fn modified_since(file: &Path, since: std::time::SystemTime) -> bool {
    let Ok(mtime) = std::fs::metadata(file).and_then(|m| m.modified()) else {
        return false;
    };
    // The kernel stamps files from a coarser clock than the one `since` was
    // read from (a jiffy behind at most): a write just after the compile
    // started can carry a stamp just before it.
    if mtime + RACY_MTIME_MARGIN >= since {
        return true;
    }
    let whole_second = mtime
        .duration_since(std::time::UNIX_EPOCH)
        .is_ok_and(|d| d.subsec_nanos() == 0);
    whole_second && mtime + RACY_MTIME_WINDOW >= since
}

/// The digest of a directory's listing (its entry names, sorted), for a
/// `dir:` trace row; empty when the directory cannot be read, which a hit
/// treats as "looked for, not there".
fn dir_listing_digest(dir: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return String::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    blake3::hash(names.join("\n").as_bytes())
        .to_hex()
        .to_string()
}

/// The coarsest mtime granularity a store may sit on (FAT, some NFS and
/// virtiofs mounts round to 1 s or 2 s).
const RACY_MTIME_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// How far the file-time clock may lag the wall clock `since` is read from
/// (Linux stamps from the coarse clock, up to one tick, 10 ms at HZ=100).
const RACY_MTIME_MARGIN: std::time::Duration = std::time::Duration::from_millis(20);

/// More rows than this and an entry stays in memory: see `ensure_module_as`.
const TRACE_ROWS_MAX: usize = 256;

/// A sheet's inputs beyond its own bytes (those are in the key) as
/// constructive-trace rows, so a warm hit re-checks each:
/// - the files it pulled in (`@import`s inlined into its output, Sass
///   partials, PostCSS dependencies) and the files its PostCSS plugins read
///   on their own, each with its digest (empty where the plugin looked and
///   found nothing);
/// - the paths its imports were looked for at before they resolved, as
///   digest-less rows: a file created there later shadows the hit;
/// - the directories a `dir-dependency` expansion walked and the ones a
///   plugin listed, as listing rows (`dir:<path>`): a file added under one
///   is a miss. A directory an import probed and found missing is one too,
///   with the empty listing.
///
/// A path both read and probed missing (changed under the compile) keeps
/// the read's digest; the mtime check sees to the rest. Host scratch is
/// oj's own machinery, not an input.
fn css_trace_rows(root: &Path, sheet: &Path, css: &CssState) -> Vec<oj_cache::TraceRow> {
    let scratch = oj_cache::cache_base(root);
    let sheet = normalize(sheet);
    let mut rows: Vec<oj_cache::TraceRow> = Vec::new();
    let digested = |file: &Path| oj_cache::TraceRow {
        digest: std::fs::read(file)
            .map(|bytes| blake3::hash(&bytes).to_hex().to_string())
            .unwrap_or_default(),
        id: file.to_string_lossy().into_owned(),
    };
    let listed = |dir: &Path| oj_cache::TraceRow {
        digest: dir_listing_digest(dir),
        id: format!("dir:{}", dir.display()),
    };
    let own = |p: &Path| *p == sheet || p.starts_with(&scratch);
    for file in css.deps.iter().chain(&css.read_files) {
        let file = normalize(file);
        if !own(&file) {
            rows.push(digested(&file));
        }
    }
    for file in &css.missing.files {
        let file = normalize(file);
        if !own(&file) {
            rows.push(oj_cache::TraceRow {
                id: file.to_string_lossy().into_owned(),
                digest: String::new(),
            });
        }
    }
    for dir in css.listed_dirs.iter().chain(&css.read_dirs) {
        let dir = normalize(dir);
        if !dir.starts_with(&scratch) {
            rows.push(listed(&dir));
        }
    }
    for dir in &css.missing.dirs {
        rows.push(oj_cache::TraceRow {
            id: format!("dir:{}", normalize(dir).display()),
            digest: String::new(),
        });
    }
    // One row per path: the read's digest ahead of a probe's absence, a
    // listing's digest ahead of a missing directory's.
    rows.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then(a.digest.is_empty().cmp(&b.digest.is_empty()))
    });
    rows.dedup_by(|b, a| a.id == b.id);
    rows
}

async fn file_stamp(file: &Path) -> Option<FileStamp> {
    let meta = tokio::fs::metadata(file).await.ok()?;
    meta.modified().ok().map(|mtime| (mtime, meta.len()))
}

/// Whether this serve counts toward what the pages may show, for the
/// editor's HMR gate (`ContentIndex::served`): only with a gate, and only for
/// a file of the app's own (not a dep, not a plugin-provided inline module).
/// A plugin `load` that replaces the file's bytes records bytes no file
/// has, which keeps a rewrite of the file from ever reading as no change:
/// the safe side.
fn serves_tracked(state: &ServerState, file: &Path, preloaded: bool) -> bool {
    state.hmr_gate.is_some() && !preloaded && crate::hmr::gate_relevant(file)
}

/// The memory-cached module for an unchanged file, found without reading it.
/// `hook` is the file's hook id, the importer id its package type is read for.
fn warm_hit(
    state: &ServerState,
    hook: &str,
    url: &str,
    stamp: Option<FileStamp>,
) -> Option<Compiled> {
    let (mtime, size) = stamp?;
    // A package.json that changed how Node reads the file changes the
    // compile's key, though the file itself is as it was.
    if !state.importer_formats.current(url, hook) {
        return None;
    }
    let key = state
        .mtime_keys
        .lock()
        .unwrap()
        .get(url)
        .filter(|(t, s, _)| *t == mtime && *s == size)
        .map(|(_, _, k)| *k)?;
    let module = memory_hit(state, url, &key)?;
    Some((key, module))
}

/// The plugin hook id: the file path WITH the url's query, like Vite (the router
/// code-splitter emits a different variant per query, keyed off the id). Also
/// the id Vite's import analysis reads a module's package type for.
fn hook_id(file: &Path, url: &str) -> String {
    match url.split_once('?') {
        Some((_, q)) => format!("{}?{}", file.display(), q),
        None => file.to_string_lossy().into_owned(),
    }
}

/// The module source: a plugin `load` result (false), else the file on
/// disk (true).
async fn load_source(
    state: &ServerState,
    file: &Path,
    hook: &str,
    url: &str,
    is_dep: bool,
) -> Result<(String, bool), String> {
    if let Some(code) = plugin_load(state, file, hook, url, is_dep).await? {
        return Ok((code, false));
    }
    let source = bytes_to_string(
        tokio::fs::read(file)
            .await
            .map_err(|err| format!("read error for {url}: {err}"))?,
    )
    .map_err(|err| format!("read error for {url}: {err}"))?;
    Ok((source, true))
}

/// Whether a plugin's `load` or `transform` filter claims the module `file`
/// is requested as (by its hook id: the path with `url`'s query). Vite's
/// transformMiddleware hands every module request to the plugin container
/// whatever its extension (`transformRequest`: resolveId, load, transform),
/// and only one nothing loads falls to the static middlewares; oj compiles
/// the extensions it knows and serves the rest as files, so a file a plugin
/// would make a module of (`.mdx` with an MDX plugin, an image under a
/// `?w=` query with an image plugin) must be routed through the pipeline by
/// this predicate (see `serve_file`), and invalidated by HMR as a module.
pub(crate) fn plugin_claims(state: &ServerState, file: &Path, url: &str) -> bool {
    if !(state.plugins_have_load || state.plugins_have_transform) {
        return false;
    }
    state
        .plugins
        .as_ref()
        .is_some_and(|host| host.hook_claims_module(&hook_id(file, url)))
}

/// [`plugin_claims`] for a served url under the root (`/src/a.mdx?q`); oj's
/// own urls (`/@fs/`, `/@id/`) are never a plugin-claimed file.
pub(crate) fn plugin_claims_url(state: &ServerState, url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url);
    let Some(rel) = path.strip_prefix('/') else {
        return false;
    };
    if crate::is_dev_server_path(path) {
        return false;
    }
    plugin_claims(state, &state.root.join(rel), url)
}

// Vite parity: plugin `load` runs before the fs read, so a plugin can replace an
// on-disk file. Gated to app source plus optimizeDeps.exclude'd deps (those go
// through plugin hooks in Vite too; pre-bundled deps never do), and reached only
// on a cold module, so the warm path pays no per-request RPC.
async fn plugin_load(
    state: &ServerState,
    file: &Path,
    load_id: &str,
    url: &str,
    is_dep: bool,
) -> Result<Option<String>, String> {
    let dep_wants_load = is_dep
        && (state.optimize_view.is_excluded(file) || {
            let path = file.to_string_lossy();
            state.dep_load_res.iter().any(|re| re.is_match(&path))
        });
    if !state.plugins_have_load || (is_dep && !dep_wants_load) {
        return Ok(None);
    }
    let Some(host) = &state.plugins else {
        return Ok(None);
    };
    if !host.hook_wants_load(load_id) {
        if plugins::hook_gate_debug() {
            eprintln!("oj: hook gate skipped load for {load_id}");
        }
        return Ok(None);
    }
    // A throwing `load` fails the module like Vite (500 + overlay),
    // rather than silently reading the disk file it meant to replace.
    host.load(load_id)
        .await
        .map_err(|e| format!("plugin load error for {url}:\n{e}"))
}

/// A worktree-independent digest of what an `import.meta.glob` pattern
/// matches RIGHT NOW: the sorted workspace-spelled matches, hashed. A file
/// created or deleted under the pattern changes the digest, so a cold restart
/// re-expands instead of serving the stale expansion (HMR covers the live
/// case; this covers the cache).
fn glob_listing_digest(root: &Path, workspace: &Path, abs_pattern: &str) -> String {
    // The expansion's own matcher (picomatch's dialect: braces, classes and
    // all), never another's: the row must list what the compile listed, or a
    // pattern one matcher reads differently keeps a constant digest.
    let call = oj_compiler::glob::GlobCall {
        patterns: vec![abs_pattern.to_string()],
        exhaustive: false,
        case_sensitive: true,
    };
    let mut names: Vec<String> = call
        .files_in(root)
        .iter()
        .map(|p| oj_cache::store::salt_key(root, workspace, p))
        .collect();
    names.sort();
    let mut hasher = blake3::Hasher::new();
    for n in &names {
        hasher.update(n.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
}

/// Trace rows for every glob pattern a module expands, appended at compile
/// time and re-verified on warm hits. One row per affirmative pattern of each
/// call: a negation only shrinks what a call matches, so the un-negated
/// listing changes whenever the call's does (and sometimes when it does not,
/// which costs a recompile, never a stale serve).
fn glob_trace_rows(state: &ServerState, file: &Path, source: &str) -> Vec<oj_cache::TraceRow> {
    if !source.contains("import.meta.glob") {
        return Vec::new();
    }
    let workspace = &state.workspace_root_dir;
    glob_trace_patterns(source, file, &state.root, &state.glob_alias)
        .into_iter()
        .map(|pattern| oj_cache::TraceRow {
            digest: glob_listing_digest(&state.root, workspace, &pattern),
            id: format!("glob:{pattern}"),
        })
        .collect()
}

/// A map an earlier transform returned (a plugin's, StyleX's), its in-root
/// `sources` named by served path as the compile names the module itself
/// (`/src/App.tsx`): the composed map then carries no checkout's path, so a
/// cached entry means the same in every worktree. `sourcesContent` is
/// embedded, so the name is a label; out-of-root sources stay as written.
pub(crate) fn served_map_sources(root: &Path, map: String) -> String {
    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&map) else {
        return map;
    };
    let canonical = canonical_root(root);
    let Some(sources) = json.get_mut("sources").and_then(|s| s.as_array_mut()) else {
        return map;
    };
    let mut changed = false;
    for source in sources.iter_mut() {
        let Some(path) = source.as_str() else {
            continue;
        };
        let rel = std::iter::once(root)
            .chain(canonical.as_deref())
            .find_map(|r| oj_cache::store::rel_key(r, Path::new(path)));
        if let Some(rel) = rel.filter(|r| !r.is_empty()) {
            *source = serde_json::Value::String(format!("/{rel}"));
            changed = true;
        }
    }
    if changed {
        json.to_string()
    } else {
        map
    }
}

/// `canonicalize(root)`, once per root: a plugin map is rewritten per module
/// and the root does not move while a server runs.
fn canonical_root(root: &Path) -> Option<PathBuf> {
    static ROOTS: std::sync::Mutex<Option<HashMap<PathBuf, Option<PathBuf>>>> =
        std::sync::Mutex::new(None);
    let mut roots = ROOTS.lock().unwrap_or_else(|e| e.into_inner());
    roots
        .get_or_insert_with(HashMap::new)
        .entry(root.to_path_buf())
        .or_insert_with(|| std::fs::canonicalize(root).ok())
        .clone()
}

/// The affirmative patterns a module's globs expand, resolved as the compile
/// resolves them (root-led and aliased ones included), so a trace row lists
/// what the expansion actually read.
pub(crate) fn glob_trace_patterns(
    source: &str,
    file: &Path,
    root: &Path,
    alias: &[(String, String)],
) -> Vec<String> {
    oj_compiler::glob::glob_patterns_aliased(source, file, Some(root), &|id| {
        oj_compiler::glob::string_alias(alias, id)
    })
    .into_iter()
    .flat_map(|call| call.patterns)
    .filter(|pattern| !pattern.starts_with('!'))
    .collect()
}

fn record_glob_importer(state: &ServerState, file: &Path, url: &str, source: &str) {
    if !source.contains("import.meta.glob") {
        return;
    }
    let patterns: Vec<oj_compiler::glob::GlobMatcher> =
        oj_compiler::glob::glob_patterns_aliased(source, file, Some(&state.root), &|id| {
            oj_compiler::glob::string_alias(&state.glob_alias, id)
                .or_else(|| state.resolver.glob_mapped(file, id))
        })
        .iter()
        .map(|call| call.matcher())
        .collect();
    let clean = url.split('?').next().unwrap_or(url).to_string();
    let mut globs = state.glob_importers.lock().unwrap();
    if patterns.is_empty() {
        globs.remove(&clean);
    } else {
        globs.insert(clean, patterns);
    }
}

struct CompileKey {
    key: oj_cache::ModuleKey,
    /// tsconfig class-field semantics, decided ONCE from the real path: the
    /// compile may run on a synthetic one (`x.svg` -> `x.svg.tsx`).
    class_field_semantics: bool,
    /// tsconfig `verbatimModuleSyntax`, decided from the real path too.
    verbatim_module_syntax: bool,
    /// How Node reads the file, decided from the real path too.
    importer_format: oj_compiler::interop::ImporterFormat,
    /// The key carries this process's invalidation counter (an edit this
    /// session hard-invalidated the module): a key of this session alone.
    invalidated: bool,
}

/// The newest HMR stamp among a module's imports, by their served urls: what
/// a compile of the module bakes into its import specifiers (Vite's
/// importAnalysis appends `?t=<lastHMRTimestamp>` to each import of a stamped
/// module). Read off the graph's edges by `ModuleGraph::imports_timestamp` when
/// the module has been served; off a compiled module's own import list here.
fn imports_stamp_of(state: &ServerState, imports: &[String]) -> u64 {
    let graph = state.graph.lock().unwrap();
    imports
        .iter()
        .filter(|s| s.starts_with('/') && !state.oj_paths.owns(s) && !is_worker_query(s))
        .map(|s| graph.hmr_timestamp(&import_node(s)))
        .max()
        .unwrap_or(0)
}

/// [`imports_stamp_of`] for a module the graph knows: 0 for one it has no
/// edges for yet (never served), which its compile settles.
fn imports_stamp_known(state: &ServerState, url: &str) -> u64 {
    state
        .graph
        .lock()
        .unwrap()
        .imports_timestamp(Path::new(graph_url(url)))
}

/// The memory cache key, also recorded against the file's stamp for the warm
/// path. `source` is the source's hash, computed once per compile
/// ([`oj_cache::source_hash`]), since a compile may be keyed twice.
/// `imports_stamp` is the newest HMR stamp among the module's imports (see
/// [`imports_stamp_of`]), folded in so an unchanged importer recompiles after
/// a dep update and its import carries the new `?t=`, and so a cached compile
/// is found only under the stamps it bakes in. `importer` is the id Vite's
/// import analysis has for the module, its hook id.
#[allow(clippy::too_many_arguments)]
fn compile_key(
    state: &ServerState,
    file: &Path,
    url: &str,
    importer: &str,
    source: &oj_cache::SourceHash,
    is_server: bool,
    stamp: Option<FileStamp>,
    imports_stamp: u64,
    // What a compile already ran under: its re-key must not read a
    // package.json or a tsconfig that changed since.
    pinned: Option<&CompileKey>,
) -> CompileKey {
    let mode = if is_server { "server" } else { "dev" };
    let invalidated = state
        .graph
        .lock()
        .unwrap()
        .invalidation_timestamp(Path::new(graph_url(url)));
    let mut mode_key = if imports_stamp > 0 {
        format!("{mode}@{imports_stamp}")
    } else {
        mode.to_string()
    };
    // A file change hard-invalidated it (a stylesheet whose inlined dep
    // changed): the next request re-transforms, HMR on or off.
    if invalidated > 0 {
        mode_key.push_str(&format!("+inv{invalidated}"));
    }
    // tsconfig class-field semantics change the output, so they are part of
    // the key; so does `verbatimModuleSyntax`, the imports the transform
    // keeps. One lookup of the nearest tsconfig answers both.
    let (class_field_semantics, verbatim_module_syntax) = match pinned {
        Some(pinned) => (pinned.class_field_semantics, pinned.verbatim_module_syntax),
        None => oj_compiler::tsconfig::transform_settings(file),
    };
    if class_field_semantics {
        mode_key.push_str("+setcf");
    }
    if verbatim_module_syntax {
        mode_key.push_str("+vms");
    }
    // So does the importer's package type: the interop of a namespace or
    // dynamic import of a CommonJS dep follows it.
    let importer_format = pinned
        .map(|pinned| pinned.importer_format)
        .unwrap_or_else(|| {
            crate::plugin_routes::importer_format(&state.importer_formats, importer)
        });
    state.importer_formats.compiled(url, importer_format);
    if importer_format.esm {
        mode_key.push_str("+esm");
    } else if importer_format.explicit {
        mode_key.push_str("+cjs");
    }
    // The pre-bundle's browser version salts the key: a dep re-optimization
    // changes the optimized URLs, so modules compiled against the old map
    // must miss (Vite invalidates its whole module graph on that reload).
    mode_key.push_str("+deps");
    mode_key.push_str(&state.optimized.browser_version());
    if let Some(stylex) = &state.stylex {
        mode_key.push_str("+stylex");
        mode_key.push_str(stylex.fingerprint());
    }
    // Redirected keys change the output: a compile from before they were
    // configured (or with another list) must miss.
    if let Some(env) = &state.runtime_env {
        mode_key.push_str("+rtenv");
        mode_key.push_str(&env.cache_salt());
    }
    // /@fs URLs under the workspace key by their relative spelling, so a
    // hoisted dep's path-free entry is one entry for every worktree.
    let key = oj_cache::module_key(
        source,
        &crate::rewrite::key_url(&state.workspace_root_dir, url),
        &mode_key,
    );
    if let Some((mtime, size)) = stamp {
        state
            .mtime_keys
            .lock()
            .unwrap()
            .insert(url.to_string(), (mtime, size, key));
    }
    CompileKey {
        key,
        class_field_semantics,
        verbatim_module_syntax,
        importer_format,
        invalidated: invalidated > 0,
    }
}

/// A persistent entry under `disk_key`, when it may be served as it is.
/// `imports_stamp` is the stamp the request keyed on: a module the graph has
/// no edges for yet keys on no import stamps, which finds an entry compiled
/// when none of its imports had been updated. Its imports may have been
/// since (a module first requested after an update of a dep of its): served
/// as is, it would name the dep's bare url while the importers recompiled
/// after the update name the stamped one, two instances of one module in
/// the page. Vite's transform cache lives per server, so a first transform
/// always sees the current stamps; the on-disk entry is used only when it
/// bakes in the stamps of now. Cached post-transform code may also import a
/// plugin-served virtual whose content lives only in plugin memory
/// (wyw-in-js cssLookup) and 404s on a warm start: the transform runs again
/// for an entry whose imports name a filesystem path with no file on disk.
fn persistent_hit(
    state: &ServerState,
    disk_key: &str,
    is_dep: bool,
    imports_stamp: u64,
) -> Option<Arc<CachedModule>> {
    let module = Arc::new(
        state
            .cache
            .get(disk_key)?
            // Expand ws:/mono: metadata against THIS worktree's roots.
            .rehomed(&state.root, &state.workspace_root_dir),
    );
    if imports_stamp_of(state, &module.imports) != imports_stamp {
        return None;
    }
    // An import the entry resolved to a file with no file there now: a
    // plugin-served virtual of the session that compiled it, or a file that
    // moved since (`./Foo` to `Foo/index.tsx` on a branch switch, the
    // importer untouched). A compile resolves it anew; the hit would 404.
    let needs_retransform = !is_dep
        && imports_a_plugin_virtual(
            &module.imports,
            &state.root,
            &state.workspace_root_dir,
            &state.dir_cache,
        );
    // Constructive-trace verification: every side input recorded at build
    // time must still digest the same, or the entry is a miss. File rows
    // re-hash the file (unreadable counts as changed); glob rows re-expand
    // the pattern against THIS worktree. Empty for plugin-less, glob-less
    // modules, which cost nothing.
    let trace_stale = module.trace.iter().any(|row| {
        if let Some(pattern) = row.id.strip_prefix("glob:") {
            return glob_listing_digest(&state.root, &state.workspace_root_dir, pattern)
                != row.digest;
        }
        if let Some(dir) = row.id.strip_prefix("dir:") {
            return dir_listing_digest(Path::new(dir)) != row.digest;
        }
        match std::fs::read(&row.id) {
            Ok(bytes) => blake3::hash(&bytes).to_hex().to_string() != row.digest,
            // Looked for and not found at compile time: still not there.
            Err(_) => !row.digest.is_empty(),
        }
    });
    (!needs_retransform && !trace_stale).then_some(module)
}

/// Remote read-through: on a local shared-store miss, ask the substituter
/// for this exact key. The fetched entry lands in the local shared store (so
/// the next worktree on this machine never asks again) and then passes the
/// same admission path as a local hit: rehome, the stamp check, the
/// plugin-virtual check, and trace verification against this worktree.
async fn remote_hit(
    state: &Arc<ServerState>,
    disk_key: &str,
    is_dep: bool,
    imports_stamp: u64,
) -> Option<Arc<CachedModule>> {
    let remote = state.remote_store.as_ref()?;
    let stored = remote.fetch_module(disk_key).await?;
    let (st, dk) = (Arc::clone(state), disk_key.to_string());
    tokio::task::spawn_blocking(move || {
        st.cache.put(&dk, &stored);
        persistent_hit(&st, &dk, is_dep, imports_stamp)
    })
    .await
    .ok()
    .flatten()
}

/// A disk hit skipped the plugin chain, so its `moduleParsed` never fired on
/// the host: fired once per key here, as a compile fires it there.
pub(crate) async fn replay_module_parsed(
    state: &Arc<ServerState>,
    file: &Path,
    key: &oj_cache::ModuleKey,
    is_dep: bool,
    is_server: bool,
) {
    if !state.plugins_use_module_parsed || is_dep || is_server {
        return;
    }
    if !state.parsed_fired.lock().unwrap().insert(*key) {
        return;
    }
    if let Some(host) = &state.plugins {
        let _ = host.module_parsed(&file.to_string_lossy()).await;
    }
}

/// A plain-id app module served from the store, its hosted transform not run
/// here (see `ServerState::restored_bases`).
fn note_restored_base(state: &ServerState, file: &Path, url: &str, is_dep: bool, is_server: bool) {
    if is_dep || is_server || !state.plugins_have_transform || url.contains('?') {
        return;
    }
    state
        .restored_bases
        .lock()
        .unwrap()
        .insert(file.to_string_lossy().into_owned());
}

/// Before a query variant of `file` compiles fresh: when the plain file was
/// a store hit this session, its hosted transform runs once more, output
/// dropped, so a plugin that derives the variant from what it saw of the
/// plain id has seen it. Vite never compiles the variant first (the plain
/// id's transform is what emits the variant's import), and a store hit must
/// not be the one way that order breaks.
async fn replay_base_transform(state: &ServerState, file: &Path, transform_id: &str, is_dep: bool) {
    if is_dep || !transform_id.contains('?') {
        return;
    }
    let base = file.to_string_lossy().into_owned();
    if !state.restored_bases.lock().unwrap().remove(&base) {
        return;
    }
    let Some(host) = state
        .plugins
        .as_ref()
        .filter(|_| state.plugins_have_transform)
    else {
        return;
    };
    let Ok(bytes) = tokio::fs::read(file).await else {
        return;
    };
    let Ok(source) = bytes_to_string(bytes) else {
        return;
    };
    if !host.hook_wants_transform(&base, &source) {
        return;
    }
    let resolved =
        resolved_imports_json(&state.resolver, &state.fs_allow, &source, file, Some(state));
    if let Err(err) = host.transform(&source, &base, &resolved).await {
        eprintln!("oj: replaying the transform of {base} ahead of {transform_id} failed: {err}");
    }
}

pub(crate) struct Transformed {
    pub(crate) code: String,
    pub(crate) watch_files: Vec<String>,
    /// Side files the plugin hooks read, for the entry's trace.
    read_files: Vec<String>,
    /// Directories the plugin hooks listed, for the entry's trace.
    read_dirs: Vec<String>,
    maps: Vec<String>,
}

pub(crate) async fn plugin_transform(
    state: &ServerState,
    file: &Path,
    transform_id: &str,
    source: String,
    is_dep: bool,
) -> Result<Transformed, String> {
    plugin_transform_phase(state, file, transform_id, source, is_dep, None).await
}

/// [`plugin_transform`] for one slot of a stylesheet's chain (`"pre"`,
/// `"normal"` or `"post"`, around Vite's core CSS plugins), or the whole
/// chain without one.
pub(crate) async fn plugin_transform_phase(
    state: &ServerState,
    file: &Path,
    transform_id: &str,
    source: String,
    is_dep: bool,
    phase: Option<&str>,
) -> Result<Transformed, String> {
    let untouched = |code| Transformed {
        read_files: Vec::new(),
        read_dirs: Vec::new(),
        code,
        watch_files: Vec::new(),
        maps: Vec::new(),
    };
    let dep_wants_transform = is_dep
        && (state.optimize_view.is_excluded(file)
            || state
                .dep_transform_res
                .iter()
                .any(|re| re.is_match(&source)));
    let host = match &state.plugins {
        Some(host) if state.plugins_have_transform && (!is_dep || dep_wants_transform) => host,
        _ => return Ok(untouched(source)),
    };
    if !host.hook_wants_transform(transform_id, &source) {
        if plugins::hook_gate_debug() {
            eprintln!("oj: hook gate skipped transform for {transform_id}");
        }
        return Ok(untouched(source));
    }
    let transformed = match phase {
        Some(phase) => host.transform_phase(&source, transform_id, phase).await,
        None => {
            let resolved =
                resolved_imports_json(&state.resolver, &state.fs_allow, &source, file, Some(state));
            state.restored_bases.lock().unwrap().remove(transform_id);
            host.transform(&source, transform_id, &resolved).await
        }
    };
    match transformed {
        Ok(t) => Ok(Transformed {
            code: t.code,
            watch_files: t.watch_files,
            read_files: t.reads,
            read_dirs: t.read_dirs,
            maps: t.maps,
        }),
        // Vite fails the request with the plugin's error (code frame in the
        // overlay); serving the untransformed source would ship wrong code.
        Err(e) => Err(format!(
            "plugin transform error for {}:\n{e}",
            file.display()
        )),
    }
}

/// css.preprocessorOptions.<less|stylus>: `additionalData` is prepended,
/// everything else goes to the preprocessor as its options (Vite parity).
async fn preprocess_less_stylus(
    state: &Arc<ServerState>,
    url: &str,
    source: String,
) -> Result<String, String> {
    let lang = sidecar::preprocess_lang(url).unwrap_or("stylus");
    let cfg = state.css_config.clone().map(|c| oj_config::OjConfig {
        css: Some(c),
        ..Default::default()
    });
    let (data, opts) = match &cfg {
        Some(c) => (
            oj_config::css_additional_data(c, lang),
            oj_config::css_preprocessor_json(c, lang),
        ),
        None => (None, serde_json::Value::Null),
    };
    let opts = match lang {
        "sss" => sidecar::sss_engine_options(&state.css_resolve.as_ref()),
        _ => opts,
    };
    let with_data = match data {
        Some(d) if !d.is_empty() => format!("{d}\n{source}"),
        _ => source,
    };
    run_preprocess_engine(state, url, &with_data, opts)
        .await
        .map_err(|e| format!("css preprocess error for {url}: {e}"))
}

#[derive(Default)]
struct CssState {
    /// Pulled-in files (@import targets, sass loads), collected for the module graph.
    deps: Vec<PathBuf>,
    /// Where its imports were looked for and not found before they resolved
    /// (the candidates ahead of each hit): trace rows, so a file created at
    /// one of them later is a miss. Empty without the store.
    missing: oj_css::Missing,
    /// The directories a PostCSS `dir-dependency` expansion walked: listing
    /// rows, so a file added under one is a miss. Empty without the store.
    listed_dirs: Vec<PathBuf>,
    /// What the PostCSS engine's TracingFs saw while the sheet compiled: the
    /// files its plugins read or checked for and the directories they
    /// listed. Rows of the trace, not imports of the graph. Empty without
    /// the store (no window opens).
    read_files: Vec<PathBuf>,
    read_dirs: Vec<PathBuf>,
    /// A CSS module's class map, its classes scoped in the sheet already.
    exports: Option<Vec<(String, String)>>,
    /// The text a module's default names hash, when it is not the sheet
    /// itself (a SugarSS sheet's source).
    scope_source: Option<String>,
}

/// A stylesheet as Vite's "normal" plugins get it from vite:css: Sass run (the
/// other preprocessors ran before), `@import`s inlined (postcss-import is the
/// first plugin of Vite's PostCSS chain, so imported rules go through the
/// app's plugins too), the app's PostCSS, then a CSS module's classes scoped.
async fn css_prepass(
    state: &Arc<ServerState>,
    file: &Path,
    url: &str,
    source: String,
    css: &mut CssState,
) -> Result<String, String> {
    let source = if oj_css::is_sass(url) {
        let data = sass_additional_data_for(state, url);
        let load_paths = sass_load_paths_for(state, url);
        let dir = file.parent().map(Path::to_path_buf);
        let css_resolve = state.css_resolve.clone();
        // The paths Sass probed before each hit are rows of the trace; a
        // server without the store does not collect them.
        let tracing = state.persistent_cache;
        let (compiled, deps, missing) = tokio::task::spawn_blocking(move || {
            let mut deps = Vec::new();
            let mut missing = oj_css::Missing::default();
            let opts = oj_css::SassOptions {
                load_dir: dir.as_deref(),
                additional_data: data.as_deref(),
                load_paths: &load_paths,
                resolve: css_resolve.as_ref(),
            };
            let out = if tracing {
                oj_css::compile_sass_tracing(&source, &opts, &mut deps, &mut missing)
            } else {
                oj_css::compile_sass_collecting(&source, &opts, &mut deps)
            };
            out.map(|css| (css, deps, missing))
        })
        .await
        .map_err(|e| format!("sass compile task failed for {url}: {e}"))??;
        css.deps.extend(deps);
        css.missing = missing;
        compiled
    } else {
        source
    };
    // What Vite hands PostCSS, whose CSS-module names hash it.
    let postcss_input = css.scope_source.take().unwrap_or_else(|| source.clone());
    // The same for the paths its `@import`s were looked for at.
    let source = if state.persistent_cache {
        oj_css::inline_imports_tracing(
            &source,
            file,
            &state.css_resolve.as_ref(),
            &mut css.deps,
            &mut css.missing,
        )?
    } else {
        oj_css::inline_imports_collecting(
            &source,
            file,
            &state.css_resolve.as_ref(),
            &mut css.deps,
        )?
    };
    let source = if state.has_postcss {
        let compiled = match lazy_engine(state, EngineKind::Tailwind).await {
            Ok(engine) => engine.compile_tracked(&source, url).await,
            Err(e) => Err(e),
        };
        match compiled {
            Ok((out, deps)) => {
                // The PostCSS deps join the sheet's graph imports, as Vite's
                // compileCSS adds them to the module's watch files. What
                // the expansion listed and the plugins read on their own
                // (a window was open only with the store) go to the trace.
                if let Ok(trace) = tokio::task::spawn_blocking(move || css_dep_trace(deps)).await {
                    css.deps.extend(trace.files);
                    css.listed_dirs = trace.listed;
                    css.read_files = trace.read_files;
                    css.read_dirs = trace.read_dirs;
                }
                out
            }
            Err(e) => {
                eprintln!("oj: postcss failed for {url}: {e}");
                source.into_owned()
            }
        }
    } else {
        source.into_owned()
    };
    if !oj_css::is_css_module(url) {
        return Ok(source);
    }
    let (st, id) = (Arc::clone(state), url.to_string());
    let scoped = tokio::task::spawn_blocking(move || {
        oj_css::scope_css_module(&id, &source, &postcss_input, &st.css_resolve.as_ref())
    })
    .await
    .map_err(|e| format!("css module task failed for {url}: {e}"))??;
    css.exports = scoped.exports;
    Ok(scoped.css)
}

/// A sheet's `url()`s named as Vite's dev url replacer names them (see
/// [`crate::css_urls`]), with each asset's current HMR `t=` stamp, and the
/// files they name: graph imports, so an asset edit recompiles the sheet.
pub(crate) fn rewrite_sheet_urls(
    state: &ServerState,
    sheet: &Path,
    env: &str,
    css: &str,
) -> Result<(String, Vec<PathBuf>), String> {
    let stamp = |file: &Path| {
        let url = url_of(&state.root, file);
        state.graph.lock().unwrap().hmr_timestamp(Path::new(&url))
    };
    let resolve = state.css_resolve.as_ref();
    let alias = |spec: &str| resolve.alias_spec(spec);
    // The css url resolver probes no extensions (`extensions: []`): a file
    // with another extension than the url's is not what it names.
    let package = |dir: &Path, spec: &str| {
        let file = state.resolver.resolve(dir, spec).ok()?;
        (file.extension() == Path::new(spec).extension()).then_some(file)
    };
    crate::css_urls::CssUrls {
        root: &state.root,
        public_dir: state.public_dir.as_deref(),
        urls: &state.asset_urls,
        env,
        stamp: &stamp,
        dir: sheet_dir(sheet),
        alias: &alias,
        package: &package,
    }
    .rewrite(css)
}

/// The directory a sheet's relative urls resolve against: its own, or for a
/// page's `<style>` (compiled as `<page>.css`) the page's. A page with no
/// file (a middleware's html) has none.
fn sheet_dir(sheet: &Path) -> Option<&Path> {
    let page = sheet
        .to_str()
        .and_then(|s| s.strip_suffix(".css"))
        .map(Path::new);
    (sheet.is_file()
        || page.is_some_and(|p| p.extension().is_some_and(|e| e == "html") && p.is_file()))
    .then(|| sheet.parent())
    .flatten()
}

/// A sheet's pulled-in files as its graph imports, so a dep edit hot-updates
/// it, `/@fs/` ones outside the root watched as Vite's ensureWatchedFile
/// does; the sheet itself is filtered (a self-edge is a bogus cycle).
/// Normalized first: an `@import "../../x.css"` target keeps its `..`s,
/// under the root by spelling only.
fn css_dep_imports(state: &ServerState, sheet: &Path, deps: &[PathBuf]) -> Vec<String> {
    let mut imports: Vec<String> = deps
        .iter()
        .map(|p| normalize(p))
        .filter(|p| p != sheet)
        .map(|p| {
            ensure_watched_file(state, &p);
            url_of(&state.root, &p)
        })
        .collect();
    imports.sort();
    imports.dedup();
    imports
}

#[derive(Clone, Copy)]
enum CompileKind {
    Json,
    Css,
    Script,
}

/// A `pre` plugin's resolveId answer for a bare import.
#[derive(Clone)]
pub struct PreAnswer {
    pub id: String,
    /// Imported by the id itself: in the browser only a remote URL, in a
    /// server render any id a plugin marks external.
    pub external: bool,
    /// oj's resolver gave it to a plugin's `this.resolve`, so the import takes
    /// oj's dep handling like one no plugin claimed.
    pub resolver: bool,
}

/// Vite runs `pre` plugins' resolveId before its own resolver, so each bare
/// import their filters admit is offered to them first. An answer naming oj's
/// own resolution, or the specifier's own pre-bundle (a `this.resolve`
/// passthrough), is dropped so the import takes
/// oj's dep handling unchanged.
/// The bare imports of `source` nothing resolves, as Vite's import analysis
/// finds them (`this.resolve` through every plugin, then its own resolver,
/// which fails the importer): not a `pre` plugin's answer, not oj's
/// resolver, and not the rest of the app's resolveId hooks. Asked only for
/// what oj's resolver misses, and only when a plugin has resolveId at all.
async fn unresolved_bare(
    state: &ServerState,
    file: &Path,
    source: &str,
    pre_resolved: &HashMap<String, PreAnswer>,
) -> HashSet<String> {
    let Some(host) = state
        .plugins
        .as_ref()
        .filter(|_| state.plugins_have_resolve_id)
    else {
        return HashSet::new();
    };
    let importer = file.to_string_lossy().into_owned();
    let dir = file.parent().unwrap_or(Path::new(""));
    let missed: Vec<String> = oj_compiler::interop::bare_import_specifiers(source)
        .into_iter()
        .filter(|spec| {
            is_bare_specifier(spec)
                && !state.virtual_ids.contains(spec)
                && !pre_resolved.contains_key(spec)
                && crate::rewrite::bare_import_unresolved_in(
                    crate::rewrite::Importer {
                        dir,
                        file: Some(file),
                    },
                    &state.resolver,
                    spec,
                )
        })
        .collect();
    let answers = futures_util::future::join_all(missed.into_iter().map(|spec| {
        let importer = &importer;
        async move {
            let answered = !matches!(host.resolve_id(&spec, importer).await, Ok(None));
            (spec, answered)
        }
    }))
    .await;
    answers
        .into_iter()
        .filter(|(_, answered)| !answered)
        .map(|(spec, _)| spec)
        .collect()
}

pub(crate) async fn pre_resolve_bare(
    state: &ServerState,
    file: &Path,
    source: &str,
    dep_map: &optimize::DepMap,
) -> HashMap<String, PreAnswer> {
    let Some(host) = state.plugins.as_ref() else {
        return HashMap::new();
    };
    let filters = state.pre_resolve_id_res.as_ref();
    if filters.is_some_and(Vec::is_empty) {
        return HashMap::new();
    }
    let importer = file.to_string_lossy().into_owned();
    let specs = oj_compiler::interop::bare_import_specifiers(source)
        .into_iter()
        .filter(|spec| is_bare_specifier(spec) && !state.virtual_ids.contains(spec))
        .map(|spec| {
            let aliased = crate::ssr::apply_alias(&state.aliases, &spec);
            (spec, aliased)
        })
        .filter(|(spec, aliased)| {
            filters.is_none_or(|res| {
                res.iter()
                    .any(|re| re.is_match(spec) || re.is_match(aliased))
            })
        });
    // Asked on every compile, as Vite asks on every transform; the compiled
    // module is what oj caches.
    let answers = futures_util::future::join_all(specs.map(|(spec, aliased)| {
        let importer = &importer;
        async move {
            let answer = match host.resolve_id_pre(&spec, importer, Some(&aliased)).await {
                Ok(answer) => answer,
                Err(e) => {
                    eprintln!("oj: pre resolveId of {spec} from {importer} failed: {e}");
                    None
                }
            };
            // Vite's import analysis keeps a remote URL as is, whatever its
            // `external` flag, and rewrites any other answer like a module id.
            let answer = answer.map(|a| PreAnswer {
                external: is_external_url(&a.id),
                ..a
            });
            // The specifier itself is a plugin's module id (Vite's `/@id/`),
            // not a passthrough to oj's resolution.
            let answer = answer
                .filter(|a| {
                    a.external || a.id == spec || !is_native_resolution(state, file, &spec, &a.id)
                })
                .map(|a| PreAnswer {
                    resolver: !a.external && is_resolver_answer(state, &spec, &a.id),
                    ..a
                });
            (spec, answer)
        }
    }))
    .await;
    answers
        .into_iter()
        .filter_map(|(spec, answer)| Some((spec, answer?)))
        .filter(|(spec, a)| a.external || !is_own_bundle(state, dep_map, spec, &a.id))
        .collect()
}

/// Vite's isExternalUrl: `scheme://` or protocol-relative `//`.
pub(crate) fn is_external_url(id: &str) -> bool {
    let rest = id.trim_start_matches(|c: char| c.is_ascii_lowercase());
    let rest = if rest.len() < id.len() {
        rest.strip_prefix(':').unwrap_or("x")
    } else {
        rest
    };
    rest.starts_with("//")
}

fn is_own_bundle(state: &ServerState, dep_map: &optimize::DepMap, spec: &str, id: &str) -> bool {
    optimized_file(state, id).is_some_and(|file| {
        let meta = dep_map
            .get(spec)
            .cloned()
            .or_else(|| state.optimized.meta_now(spec));
        meta.is_some_and(|meta| meta.file == file)
    })
}

fn is_resolver_answer(state: &ServerState, spec: &str, id: &str) -> bool {
    let answers = state.resolver_answers.lock().unwrap();
    answers.get(spec).is_some_and(|files| files.contains(id))
}

fn is_native_resolution(state: &ServerState, file: &Path, spec: &str, id: &str) -> bool {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    state
        .resolver
        .resolve_from(file, spec)
        .is_ok_and(|native| canonical(&native) == canonical(Path::new(id)))
}

/// The owned inputs of the blocking compile stage.
struct CompileJob {
    state: Arc<ServerState>,
    kind: CompileKind,
    /// The path the compiler sees; synthetic for svg (`.svg.tsx`) and svelte.
    file: PathBuf,
    /// The real file, as the `importer` of `/@id/` urls.
    importer_abs: String,
    dir: PathBuf,
    url: String,
    source: String,
    is_dep: bool,
    is_server: bool,
    is_svelte: bool,
    class_field_semantics: bool,
    verbatim_module_syntax: bool,
    importer_format: oj_compiler::interop::ImporterFormat,
    css: CssState,
    plugin_maps: Vec<String>,
    dep_map: Arc<optimize::DepMap>,
    /// Bare specifiers a `pre` plugin's resolveId claimed, to its answers.
    pre_resolved: HashMap<String, PreAnswer>,
    /// Bare specifiers nothing resolves: not oj's resolver, not any plugin's
    /// resolveId (see [`unresolved_bare`]).
    unresolved_bare: HashSet<String>,
}

impl CompileJob {
    fn run(self) -> Result<CachedModule, String> {
        match self.kind {
            CompileKind::Json => {
                let code = oj_compiler::json::to_esm(&self.source, &self.url)
                    .map_err(|err| format!("compile error:\n{err}"))?;
                Ok(code_module(code))
            }
            CompileKind::Css => self.compile_css(),
            CompileKind::Script => self.compile_script(),
        }
    }

    fn compile_css(self) -> Result<CachedModule, String> {
        let state = &self.state;
        let resolve = state.css_resolve.as_ref();
        let dev_sourcemap = state
            .css_config
            .as_ref()
            .and_then(|c| c.dev_sourcemap)
            .unwrap_or(false);
        let output = match self.css.exports {
            Some(_) => {
                oj_css::compile_scoped_css_dev(&self.url, &self.source, dev_sourcemap, &resolve)?
            }
            None => oj_css::compile_css_dev(&self.url, &self.source, dev_sourcemap, &resolve)?,
        };
        let dep_imports = css_dep_imports(state, &self.file, &self.css.deps);
        let trace = if state.persistent_cache {
            css_trace_rows(&state.root, &self.file, &self.css)
        } else {
            Vec::new()
        };
        // A CSS module's class map changes on edit, so it cannot self-accept
        // (Vite's css-analysis): the update climbs to the importing component.
        let is_css_module = self.css.exports.is_some();
        let inline = self
            .url
            .split_once('?')
            .is_some_and(|(_, q)| q.split('&').any(|kv| kv == "inline"));
        Ok(CachedModule {
            is_boundary: !is_css_module && !inline,
            kind: "css".into(),
            imports: dep_imports,
            css_exports: self.css.exports.unwrap_or_default(),
            trace,
            ..code_module(output.css)
        })
    }

    fn compile_script(self) -> Result<CachedModule, String> {
        let rw = ImportRewrite {
            job: &self,
            unresolved: RefCell::new(None),
            public_non_asset: RefCell::new(None),
            interop_urls: RefCell::default(),
        };
        let output = if self.is_dep {
            self.compile_dep(&rw)
        } else {
            self.compile_app(&rw)
        }
        .map_err(|err| format!("compile error:\n{err}"))?;
        if let Some(spec) = rw.public_non_asset.borrow().as_ref() {
            return Err(crate::rewrite::public_non_asset_import_error(
                &self.state.root,
                &self.file,
                &self.source,
                spec,
            ));
        }
        if let Some(spec) = rw.unresolved.borrow().as_ref() {
            return Err(unresolved_import_error(
                &self.state.root,
                &self.file,
                &self.source,
                spec,
            ));
        }
        Ok(CachedModule {
            is_boundary: self.is_svelte || (!self.is_dep && output.has_refresh_registrations()),
            hot: output.hot_accept.map(|h| oj_cache::HotMeta {
                self_accept: h.self_accepting,
                deps: h.deps,
                accepted_exports: h.accepted_exports,
            }),
            code: output.code,
            map_json: output.map_json,
            fs_allow: fs_allow_from(&self.state.root, &output.imports),
            watch_files: Vec::new(),
            import_bindings: output.import_bindings,
            imports: output.imports,
            kind: if self.is_svelte {
                "svelte".into()
            } else {
                String::new()
            },
            require_map: Vec::new(),
            css_exports: Vec::new(),
            stylex_rules: output.stylex_rules,
            trace: Vec::new(),
        })
    }

    fn compile_dep(
        &self,
        rw: &ImportRewrite<'_>,
    ) -> Result<oj_compiler::CompileOutput, oj_compiler::CompileError> {
        let (file, source) = (&self.file, &self.source);
        if !oj_compiler::cjs::has_module_syntax_pub(file, source) {
            let dep_interop = interop_node_builtins(source, file);
            let dep_src = dep_interop.as_deref().unwrap_or(source);
            // A CJS dep's `require()`s resolve with the `require` condition (Vite's
            // getConditions), so a dual package hands it its CJS build, not the ESM one.
            return oj_compiler::cjs::compile_dep(
                file,
                &self.url,
                dep_src,
                &mut |spec: &str| rw.rewrite(spec, &self.state.require_resolver),
                Some(Arc::clone(&self.state.import_meta_env)),
                None,
            );
        }
        // Gated on a cheap bare-import scan: the interop rewrite (a full
        // parse) runs only when a bare specifier maps to an interop URL.
        let interop = |spec: &str| rw.cjs_interop_url(spec);
        let dep_interop = if oj_compiler::interop::bare_import_specifiers(source)
            .iter()
            .any(|spec| interop(spec).is_some())
        {
            oj_compiler::interop::rewrite_cjs_interop_logged(
                source,
                file,
                self.importer_format,
                &self.later_transforms(),
                &|spec: &str| rw.may_need_interop(spec),
                &interop,
                &mut warn_interop_once,
            )
        } else {
            None
        };
        let dep_src = dep_interop.as_deref().unwrap_or(source);
        oj_compiler::cjs::compile_dep(
            file,
            &self.url,
            dep_src,
            &mut |spec: &str| rw.rewrite(spec, &self.state.resolver),
            Some(Arc::clone(&self.state.import_meta_env)),
            None,
        )
    }

    /// What the compile will do with the imports the interop rewrite leaves.
    fn later_transforms(&self) -> oj_compiler::interop::LaterTransforms {
        let jsx = &self.state.jsx;
        oj_compiler::interop::LaterTransforms {
            keep_value_imports: self.verbatim_module_syntax,
            jsx_classic: jsx.is_classic(),
            jsx_pragma: jsx.pragma.clone(),
            jsx_pragma_frag: jsx.pragma_frag.clone(),
        }
    }

    fn compile_app(
        &self,
        rw: &ImportRewrite<'_>,
    ) -> Result<oj_compiler::CompileOutput, oj_compiler::CompileError> {
        let interopped = oj_compiler::interop::rewrite_cjs_interop_logged(
            &self.source,
            &self.file,
            self.importer_format,
            &self.later_transforms(),
            &|spec: &str| rw.may_need_interop(spec),
            &|spec: &str| rw.cjs_interop_url(spec),
            &mut warn_interop_once,
        );
        let mut opts = dev_compile_opts(&self.state);
        if self.is_svelte {
            opts.refresh = false;
        }
        // Name the module by its served, root-relative path in its own
        // artifact (jsx __source, sourcemap sources): the compiled bytes are
        // then identical in every worktree. sourcesContent is embedded, so
        // the relative name is a label. A file outside the root but in the
        // workspace is named by its served `/@fs/@mono/<rel>` url, the same in
        // every checkout; anything else keeps its real path, which keeps its
        // entry out of the shared store.
        opts.display_path = oj_cache::store::rel_key(&self.state.root, &self.file)
            .map(|rel| format!("/{rel}"))
            .or_else(|| {
                oj_cache::store::rel_key(&self.state.workspace_root_dir, &self.file)
                    .map(|rel| format!("/@fs/@mono/{rel}"))
            })
            .map(std::path::PathBuf::from);
        // The key already folded this decision (from the original path); the
        // compile must never re-derive it from a synthetic one.
        opts.class_field_set_semantics = Some(self.class_field_semantics);
        opts.verbatim_module_syntax = Some(self.verbatim_module_syntax);
        // StyleX ran ahead of the app's plugins (see ensure_module_as).
        opts.stylex = None;
        oj_compiler::compile_module_with_maps(
            &self.file,
            interopped.as_deref().unwrap_or(&self.source),
            &opts,
            Some(&mut |spec: &str| rw.rewrite(spec, &self.state.resolver)),
            &self.plugin_maps,
        )
    }
}

/// Import specifier rewriting for one compile.
struct ImportRewrite<'a> {
    job: &'a CompileJob,
    /// First unresolvable relative import: Vite's import analysis fails the
    /// transform for it; shipping it unchanged would only 404 with no overlay.
    unresolved: RefCell<Option<String>>,
    /// First import of a file in the public dir that is not an asset: Vite's
    /// import analysis refuses it (see `rewrite::public_non_asset_import`).
    public_non_asset: RefCell<Option<String>>,
    /// The URLs the CJS interop pass wrote into the source: final already, so
    /// a catch-all resolveId filter must not send them back through `/@id/`.
    interop_urls: RefCell<std::collections::HashSet<String>>,
}

impl ImportRewrite<'_> {
    fn id_url(&self, spec: &str) -> String {
        format!(
            "/@id/{}?importer={}",
            hex_encode(spec),
            crate::rewrite::encode_importer(&self.job.state.root, &self.job.importer_abs)
        )
    }

    fn rewrite(&self, spec: &str, resolver: &OjResolver) -> Option<String> {
        let job = self.job;
        let state = &*job.state;
        // Only a plugin's resolveId can answer what oj's resolver cannot. A
        // host may run with no plugin (it hosts `server.proxy`), so its
        // presence alone says nothing.
        let plugin_fallback = state.plugins.is_some() && state.plugins_have_resolve_id;
        if spec == "virtual:oj-routes" {
            return Some("/@oj/routes.js".to_string());
        }
        if let Some(url) = state.oj_paths.vite_alias(spec) {
            return Some(url.to_string());
        }
        // @vitejs/plugin-react's refresh runtime and its virtual preamble (the
        // react-refresh and virtual-preamble plugins, which oj does natively).
        match spec {
            "/@react-refresh" => return Some(state.oj_paths.refresh_runtime.clone()),
            "@vitejs/plugin-react/preamble" | "@vitejs/plugin-react-swc/preamble" => {
                return Some(state.oj_paths.refresh_preamble.clone())
            }
            _ => {}
        }
        if self.interop_urls.borrow().contains(spec) {
            let path = Path::new(spec.split('?').next().unwrap_or(spec));
            let stamp = state.graph.lock().unwrap().hmr_timestamp(path);
            return Some(stamp_module_import(state, spec, stamp));
        }
        // Vite's URL for an optimized dep (`/node_modules/.vite/deps/react.js`),
        // written by hand or by tooling that knows Vite's cache: the import
        // of the dep itself, so the page keeps the one copy its bare imports
        // load (see `vite_dep_id`).
        if let Some(dep) = vite_dep_id(state, spec) {
            return self.rewrite(&dep, resolver);
        }
        if state.virtual_ids.contains(spec) {
            return Some(format!("/@virtual/{spec}"));
        }
        if crate::stylex::virtual_module(state, spec).is_some() {
            return Some(format!("/@id/{spec}"));
        }
        if let Some(url) = optimized_url_of(state, spec) {
            return Some(url);
        }
        if let Some(answer) = job.pre_resolved.get(spec) {
            if answer.external {
                return Some(answer.id.clone());
            }
            // Another specifier's pre-bundle, at the URL importers name it by now.
            if let Some(meta) = optimized_file(state, &answer.id)
                .and_then(|file| state.optimized.entry_by_file(file))
            {
                return Some(meta.url);
            }
            if let Some(meta) = self.resolver_answer_dep(spec, answer) {
                if !meta.needs_interop {
                    return Some(meta.url);
                }
            }
            return Some(self.pre_resolved_url(&answer.id));
        }
        // Vite runs plugins' resolveId before its own resolver: a non-bare import
        // a filter claims goes to /@id/, which falls back to disk on decline.
        if plugin_fallback
            && !is_bare_specifier(spec)
            && state.resolve_id_res.iter().any(|re| re.is_match(spec))
        {
            return Some(self.id_url(spec));
        }
        if let Some(id) = state.jsx_overrides.get(spec) {
            return Some(format!("/@presolve/{}", hex_encode(id)));
        }
        // The snapshot first, then the live map: a dep registered mid-compile
        // (by this module or a concurrent one) is in the live map only.
        if let Some(meta) = job
            .dep_map
            .get(spec)
            .cloned()
            .or_else(|| state.optimized.meta_now(spec))
        {
            if !meta.needs_interop {
                return Some(meta.url);
            }
        } else if let Some(meta) = self.register_missing_dep(spec, resolver) {
            // Vite's registerMissingImport: the import rewrites to the FUTURE
            // optimized URL at once; the dep route holds its requests until
            // the debounced re-optimization commits.
            if !meta.needs_interop {
                return Some(meta.url);
            }
            // Interop deps rewrite through cjs_interop_url, which sees the
            // registration through the live map.
        }
        // Vite's importAnalysis refuses an import of a non-asset file in the
        // public dir before it resolves it.
        if !job.is_dep
            && crate::rewrite::public_non_asset_import(
                &state.root,
                state.public_dir.as_deref(),
                &state.dir_cache,
                spec,
            )
        {
            self.public_non_asset
                .borrow_mut()
                .get_or_insert_with(|| spec.to_string());
            return None;
        }
        if let Some(url) = rewrite_specifier(
            &state.root,
            state.public_dir.as_deref(),
            crate::rewrite::Importer {
                dir: &job.dir,
                file: Some(&job.file),
            },
            resolver,
            &state.fs_allow,
            &state.dir_cache,
            spec,
            true,
        ) {
            // An `.svg` a load or transform plugin may componentize is not
            // marked `?url`: it routes through the compile path where svgr
            // can claim it (Vite parity). It carries Vite's `?import` mark
            // instead (importAnalysis's isExplicitImportRequired, on every
            // import that is neither JS nor CSS), so the url the page
            // imports is never the bare url its `<img src>` fetches. One
            // url with two bodies told apart by `Sec-Fetch-Dest` alone is
            // one a cache between the browser and the server, keying on the
            // url, can answer with the other body: the image to the module
            // script, which the browser refuses for its MIME type. Only the
            // mark oj added comes off: an import that asked for the URL
            // itself (`./logo.svg?url`) keeps it, as under Vite, where the
            // plugin's filter does not match the query form and vite:asset
            // answers.
            let url = match url.strip_suffix(".svg?url") {
                Some(base) if !spec.contains('?') => {
                    let plain = format!("{base}.svg");
                    if state.svg_url_may_be_componentized(&plain) {
                        format!("{plain}?import")
                    } else {
                        url
                    }
                }
                _ => url,
            };
            // Vite's importAnalysis appends `?t=<lastHMRTimestamp>` to imports of
            // HMR-invalidated modules so the importer loads the new version
            // (the plain svg's too: its module is the one that changed).
            let stamp = state
                .graph
                .lock()
                .unwrap()
                .hmr_timestamp(Path::new(url.split('?').next().unwrap_or(&url)));
            return Some(stamp_module_import(state, &url, stamp));
        }
        // Vite's import analysis fails an import nothing resolves; oj asked
        // every plugin's resolveId before compiling.
        if job.unresolved_bare.contains(spec) {
            self.unresolved
                .borrow_mut()
                .get_or_insert_with(|| spec.to_string());
            return None;
        }
        if plugin_fallback && is_bare_specifier(spec) {
            return Some(self.id_url(spec));
        }
        // An unclaimable bare specifier fails like Vite's importAnalysis instead
        // of shipping the bare name; SSR keeps `if (ssr) return [url, null]`.
        if !job.is_dep
            && !job.is_server
            && (relative_import_missing(&job.dir, resolver, spec)
                || crate::rewrite::bare_import_unresolved_in(
                    crate::rewrite::Importer {
                        dir: &job.dir,
                        file: Some(&job.file),
                    },
                    resolver,
                    spec,
                ))
        {
            self.unresolved
                .borrow_mut()
                .get_or_insert_with(|| spec.to_string());
        }
        None
    }

    /// The pre-bundle an import a plugin handed back as oj resolved it takes:
    /// the specifier's own, or a registration as for an unclaimed import.
    fn resolver_answer_dep(&self, spec: &str, answer: &PreAnswer) -> Option<optimize::DepMeta> {
        if !answer.resolver {
            return None;
        }
        let state = &*self.job.state;
        (self.job.dep_map.get(spec).cloned())
            .or_else(|| state.optimized.meta_now(spec))
            .or_else(|| self.register_missing_dep(spec, &state.resolver))
    }

    fn pre_resolved_url(&self, id: &str) -> String {
        pre_resolved_url(&self.job.state, id)
    }

    /// Specifiers whose named imports must read off the CJS value (module.exports)
    /// instead of linking as ESM bindings; shared by app source and served ESM deps.
    fn cjs_interop_url(&self, spec: &str) -> Option<InteropTarget> {
        let target = self.cjs_interop_target(spec)?;
        self.interop_urls.borrow_mut().insert(target.url.clone());
        Some(target)
    }

    /// Whether `spec` could need interop, answered off what is already
    /// known: nothing is resolved, and no dep is registered. A bare
    /// specifier the optimizer has not seen yet could.
    fn may_need_interop(&self, spec: &str) -> bool {
        let job = self.job;
        if let Some(dep) = vite_dep_id(&job.state, spec) {
            return self.may_need_interop(&dep);
        }
        if job.pre_resolved.contains_key(spec) || is_node_builtin(spec) {
            return true;
        }
        if is_lingui_macro_specifier(spec) {
            return false;
        }
        match job
            .dep_map
            .get(spec)
            .cloned()
            .or_else(|| job.state.optimized.meta_now(spec))
        {
            Some(meta) => meta.needs_interop,
            None => is_bare_specifier(spec),
        }
    }

    fn cjs_interop_target(&self, spec: &str) -> Option<InteropTarget> {
        let job = self.job;
        // A Vite optimized-dep URL is the dep's own import (Vite's import
        // analysis interops a named import of its optimized file the same way).
        if let Some(dep) = vite_dep_id(&job.state, spec) {
            return self.cjs_interop_target(&dep);
        }
        // A claimed CommonJS file under node_modules is served as is, so its
        // named imports read off module.exports, as for a directly served dep.
        if let Some(answer) = job.pre_resolved.get(spec) {
            if let Some(meta) = optimized_file(&job.state, &answer.id)
                .and_then(|file| job.state.optimized.entry_by_file(file))
                .or_else(|| self.resolver_answer_dep(spec, answer))
            {
                return meta.needs_interop.then(|| dep_target(meta));
            }
            let path = Path::new(&answer.id);
            let cjs = !answer.external
                && path.is_absolute()
                && path.components().any(|c| c.as_os_str() == "node_modules")
                && (is_cjs_dep_file(&job.state.cjs_dep_memo, path)
                    || job.state.optimize_view.needs_forced_interop(path));
            return cjs.then(|| {
                InteropTarget::new(self.pre_resolved_url(&answer.id), InteropKind::Served)
            });
        }
        // Builtins are browser-externalized to a stub with no named exports;
        // interop so named imports read undefined instead of failing to link.
        if is_node_builtin(spec) {
            return Some(InteropTarget::new(
                format!("/@id/{}", hex_encode(spec)),
                InteropKind::BrowserExternal,
            ));
        }
        // lingui macro entrypoints go to the shim (which has real
        // named exports), never through default-access interop.
        if is_lingui_macro_specifier(spec) {
            return None;
        }
        // Snapshot, then the live map: a dep registered mid-compile only
        // exists in the latter.
        if let Some(m) = job
            .dep_map
            .get(spec)
            .cloned()
            .or_else(|| job.state.optimized.meta_now(spec))
        {
            return m.needs_interop.then(|| dep_target(m));
        }
        if !is_bare_specifier(spec) {
            return None;
        }
        // A CJS dep missing from the pre-bundle registers here too (Vite's
        // registerMissingImport): the destructure reads off the FUTURE bundle.
        // One resolution serves it and the served-dep check below.
        let resolved = job.state.resolver.resolve_from(&job.file, spec).ok()?;
        if let Some(m) = self.register_missing_dep_at(spec, &resolved) {
            return m.needs_interop.then(|| dep_target(m));
        }
        let in_node_modules = resolved
            .components()
            .any(|c| c.as_os_str() == "node_modules");
        // Directly-served bare CJS dep (excluded, or discovery off): interop
        // at the importer. node_modules-only so aliased app source is never
        // treated as a dep; optimizeDeps.needsInterop forces the rewrite even
        // when static analysis reads the dep as ESM.
        if in_node_modules
            && (is_cjs_dep_file(&job.state.cjs_dep_memo, &resolved)
                || job.state.optimize_view.needs_forced_interop(&resolved))
        {
            allow_root(&job.state.fs_allow, package_root(&resolved));
            return Some(InteropTarget::new(
                url_of(&job.state.root, &resolved),
                InteropKind::Served,
            ));
        }
        None
    }

    /// Vite's registerMissingImport gate: a bare, query-free import resolving
    /// to a script entry under a real node_modules directory (a linked
    /// package's realpath escapes it, and the optimizer never bundles those).
    /// The interop guess comes from the entry's source, as Vite reads
    /// exportsData before bundling.
    fn register_missing_dep(&self, spec: &str, resolver: &OjResolver) -> Option<optimize::DepMeta> {
        let job = self.job;
        if job.is_server || !may_register_import(&job.state, &job.dir, spec) {
            return None;
        }
        let resolved = resolver.resolve_from(&job.file, spec).ok()?;
        register_missing_import(&job.state, spec, &resolved)
    }

    /// [`Self::register_missing_dep`] for a specifier the caller resolved.
    fn register_missing_dep_at(&self, spec: &str, resolved: &Path) -> Option<optimize::DepMeta> {
        let job = self.job;
        if job.is_server || !may_register_import(&job.state, &job.dir, spec) {
            return None;
        }
        register_missing_import(&job.state, spec, resolved)
    }
}

/// The cheap gates of Vite's finalizeBareSpecifier before a resolve: a bare
/// JS-able import from outside node_modules, the optimizer able to take it.
pub(crate) fn may_register_import(state: &ServerState, importer_dir: &Path, spec: &str) -> bool {
    is_bare_specifier(spec)
        && !spec.contains('?')
        && !is_node_builtin(spec)
        && !is_lingui_macro_specifier(spec)
        // Vite's skipOptimization (resolve.ts): an importer inside
        // node_modules never registers a missing dep. Pre-bundling is
        // driven by user code; an excluded package's own imports (a
        // tanstack-start tree, say) keep serving per-file. A linked
        // package's files live outside node_modules and still register.
        && !importer_dir.components().any(|c| c.as_os_str() == "node_modules")
        // The cheap gates (discovery off, optimizer dead, excluded, failed)
        // before the CJS sniff.
        && state.optimized.may_register(spec)
}

/// Whether `resolved` is a dependency file the optimizer bundles: a JS type
/// under node_modules (Vite's isOptimizable and isInNodeModules).
pub(crate) fn is_optimizable_dep_file(resolved: &Path) -> bool {
    let optimizable = resolved
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts"));
    let real = std::fs::canonicalize(resolved).unwrap_or_else(|_| resolved.to_path_buf());
    optimizable && real.components().any(|c| c.as_os_str() == "node_modules")
}

/// Vite's registerMissingImport for `spec`, which resolved to `resolved`,
/// once [`may_register_import`] holds: the future bundle's entry.
pub(crate) fn register_missing_import(
    state: &ServerState,
    spec: &str,
    resolved: &Path,
) -> Option<optimize::DepMeta> {
    if !is_optimizable_dep_file(resolved) {
        return None;
    }
    let needs_interop = is_cjs_dep_file(&state.cjs_dep_memo, resolved)
        || state.optimize_view.needs_forced_interop(resolved);
    state.optimized.register_missing(spec, needs_interop)
}

/// A real file goes through the module pipeline under its own url, so every
/// importer shares one module instance; any other id is plugin-loaded.
pub(crate) fn pre_resolved_url(state: &ServerState, id: &str) -> String {
    let (file, query) = id.split_once('?').map_or((id, None), |(f, q)| (f, Some(q)));
    // A root-relative id (`/src/x.js`) names a file under the root, as Vite's
    // normalizeResolvedIdToUrl takes it for a URL.
    let under_root = file
        .strip_prefix('/')
        .map(|rel| crate::rewrite::normalize(&state.root.join(rel)))
        .filter(|p| p.starts_with(&state.root) && p.is_file());
    let path = match &under_root {
        Some(p) if !Path::new(file).is_file() => p.as_path(),
        _ => Path::new(file),
    };
    if !path.is_absolute() || !path.is_file() {
        return format!("/@presolve/{}", hex_encode(id));
    }
    // Vite's safe module paths: a file an import resolved to is servable.
    allow_root(&state.fs_allow, path.to_path_buf());
    let url = url_of(&state.root, path);
    let stamp = state.graph.lock().unwrap().hmr_timestamp(Path::new(&url));
    let url = stamp_module_import(state, &url, stamp);
    match query {
        Some(q) if url.contains('?') => format!("{url}&{q}"),
        Some(q) => format!("{url}?{q}"),
        None => url,
    }
}

/// A client bare import's pre-bundle id, as vite:resolve's tryOptimizedResolve
/// answers it: the bundle's path with its version, as Vite's is.
pub(crate) fn optimized_dep_id(state: &ServerState, spec: &str) -> Option<String> {
    Some(dep_id_of(state, &state.optimized.meta_now(spec)?))
}

/// A pre-bundle's id: its file in the deps dir, versioned as its URL is
/// (Vite's getOptimizedDepId).
pub(crate) fn dep_id_of(state: &ServerState, meta: &optimize::DepMeta) -> String {
    let file = state.optimized.dir().join(&meta.file);
    match meta.url.split_once('?') {
        Some((_, query)) => format!("{}?{query}", file.display()),
        None => file.display().to_string(),
    }
}

/// The URL a pre-bundle's own path (`this.resolve`'s answer for a dep) is
/// served at, as Vite's normalizeResolvedIdToUrl maps its deps dir: one module
/// instance however an importer names it.
pub(crate) fn optimized_url_of(state: &ServerState, id: &str) -> Option<String> {
    state.optimized.url_by_file(optimized_file(state, id)?)
}

/// The pre-bundle entry an optimized id names: its file name.
pub(crate) fn optimized_file<'a>(state: &ServerState, id: &'a str) -> Option<&'a str> {
    let path = Path::new(id.split('?').next().unwrap_or(id));
    (path.parent()? == state.optimized.dir()).then(|| path.file_name()?.to_str())?
}

/// The dep a Vite optimized-dep URL names (`/node_modules/.vite/deps/
/// react-dom_client.js?v=…` is `react-dom/client`, under the config's
/// `cacheDir` as Vite resolves it): one the optimizer knows,
/// else the installed dependency the flat stem decodes to, which the caller
/// registers as a bare import of it would. A page written against Vite's
/// cache paths (a script, a retained test) then shares the pre-bundle the
/// app's own imports load; Vite's `?v=` is its browserHash, meaningless here,
/// and is dropped. `None` for any other specifier, or a stem that names no
/// dependency of the project.
pub(crate) fn vite_dep_id(state: &ServerState, spec: &str) -> Option<String> {
    let file = spec.strip_prefix(state.vite_deps_prefix.as_str())?;
    let file = file.split('?').next().unwrap_or(file);
    let flat = file.strip_suffix(".js")?;
    if flat.is_empty() || flat.contains('/') {
        return None;
    }
    if let Some((dep, _)) = state
        .optimized
        .find_dep(|dep| optimize::vite_flat_id(dep) == flat)
    {
        return Some(dep);
    }
    optimize::vite_flat_candidates(flat)
        .into_iter()
        .find(|dep| {
            may_register_import(state, &state.root, dep)
                && state
                    .resolver
                    .resolve(&state.root, dep)
                    .is_ok_and(|resolved| is_optimizable_dep_file(&resolved))
        })
}

pub(crate) fn package_root(path: &Path) -> PathBuf {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d.join("package.json").is_file() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }
    path.parent().unwrap_or(path).to_path_buf()
}

pub(crate) fn fs_allow_from(root: &Path, imports: &[String]) -> Vec<String> {
    let workspace = crate::rewrite::workspace_of(root);
    imports
        .iter()
        .filter_map(|i| i.split('?').next().unwrap_or(i).strip_prefix("/@fs"))
        .map(|p| {
            package_root(&crate::rewrite::fs_url_to_path(&workspace, p))
                .display()
                .to_string()
        })
        .collect()
}

/// The module graph's url for a stylesheet's `?direct` request: the sheet's
/// own, a `<link>` updating with it. A `?inline` request is a node of its
/// own, as Vite's module, and never self-accepts: its importer holds the
/// text, so an edit reaches the importer.
pub(crate) fn graph_url(url: &str) -> &str {
    match url.split_once('?') {
        Some((path, "direct")) => path,
        _ => url,
    }
}

/// A stylesheet's own url, without a `?direct` or `?inline` request's query.
pub(crate) fn sheet_url(url: &str) -> &str {
    match url.split_once('?') {
        Some((path, "direct" | "inline")) => path,
        _ => url,
    }
}

/// The graph node an import names: its file, or a stylesheet's `?inline`
/// module.
fn import_node(spec: &str) -> Cow<'_, Path> {
    let (path, query) = spec.split_once('?').unwrap_or((spec, ""));
    let style = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_style_ext);
    if style && query.split('&').any(|kv| kv == "inline") {
        Cow::Owned(PathBuf::from(format!("{path}?inline")))
    } else {
        Cow::Borrowed(Path::new(path))
    }
}

/// Calls `each` with a sheet's url and its `?direct` and `?inline` requests:
/// what an invalidation of its file forgets. One buffer serves both
/// variants, as an update's chain can run to hundreds of modules.
pub(crate) fn for_url_variants(url: &str, mut each: impl FnMut(&str)) {
    each(url);
    let mut variant = String::with_capacity(url.len() + "?direct".len());
    variant.push_str(url);
    variant.push_str("?direct");
    each(&variant);
    variant.truncate(url.len());
    variant.push_str("?inline");
    each(&variant);
}

pub(crate) fn register_in_graph(state: &ServerState, url: &str, module: &CachedModule) {
    let url = graph_url(url);
    // Every path that hands out a module (compile, memory, disk) lands here,
    // so the stylesheet always holds the variant being served.
    crate::stylex::record(state, url, &module.stylex_rules);
    if !module.fs_allow.is_empty() {
        let mut allow = state.fs_allow.lock().unwrap();
        for p in &module.fs_allow {
            // Raw AND canonical: `fs_gate` checks the canonical request path.
            insert_allow_root(&mut allow, PathBuf::from(p));
        }
    }
    for p in &module.watch_files {
        // Vite's addWatchFile goes through ensureWatchedFile too: an
        // outside-root watch file otherwise never produces an event.
        ensure_watched_file(state, Path::new(p));
    }
    let mut graph = state.graph.lock().unwrap();
    let local = |s: &&String| s.starts_with('/') && !state.oj_paths.owns(s) && !is_worker_query(s);
    // Borrowed from the module's own import list: a warm re-register of an
    // unchanged module allocates nothing for them.
    let mut local_imports: Vec<Cow<'_, Path>> = module
        .imports
        .iter()
        .filter(local)
        .map(|s| import_node(s))
        .collect();
    // A file the module's plugins watched while loading or transforming it
    // is one of its imports, as in Vite (`_addedImports`). For a sheet it is
    // a file-only entry, a node of its own beside the module the file may
    // also be (css.ts `createFileOnlyEntry`); for any other module
    // importAnalysis adds the file's url to the imported urls, so it is the
    // node of that url, the file's own module when it is one. After the real
    // imports: `named` below pairs those by position.
    let sheet = crate::css_serve::is_style_url(url);
    // Read under its lock, which nothing below takes: css_post, the writer,
    // holds it alone.
    let post_watched = state.post_watch.lock().unwrap();
    let post_watch: &[String] = post_watched.get(url).map_or(&[], Vec::as_slice);
    if !module.watch_files.is_empty() || !post_watch.is_empty() {
        // One pass, whatever the list's length: Tailwind's sheet watches
        // every source of the app, and is registered each time it is served.
        let mut have: HashSet<Cow<'_, Path>> = local_imports.iter().cloned().collect();
        let mut watch_only = Vec::new();
        for file in module.watch_files.iter().chain(post_watch) {
            let node = if sheet {
                crate::hmr::watch_node(state, Path::new(file))
            } else {
                crate::hmr::watch_url_node(state, Path::new(file))
            };
            if node != Path::new(url) && !have.contains(node.as_path()) {
                if !sheet {
                    watch_only.push(node.clone());
                }
                local_imports.push(Cow::Owned(node.clone()));
                have.insert(Cow::Owned(node));
            }
        }
        if !sheet {
            state
                .watch_edges
                .lock()
                .unwrap()
                .set(Path::new(url), watch_only);
        }
    } else if !sheet {
        let mut edges = state.watch_edges.lock().unwrap();
        edges.set(Path::new(url), Vec::new());
    }
    let pruned = graph.set_imports(Path::new(url), &local_imports);
    // The url each import is named by, which a page's preload of it asks for
    // (`/src/a.md?raw`, never the bare file). Not a pre-bundled dependency's:
    // its `?v=` moves with every rerun, and the page looks its url up.
    let named = module
        .imports
        .iter()
        .filter(local)
        .zip(&local_imports)
        .filter(|(s, _)| !s.starts_with("/@oj-deps/"))
        .map(|(s, node)| (&**node, s.as_str()));
    graph.set_import_urls(Path::new(url), named);
    // Not a sheet's watch files: no page holds one (Vite's css-analysis
    // ignores what `updateModuleInfo` returns for its file-only entries).
    let pruned: Vec<PathBuf> = pruned
        .into_iter()
        .filter(|p| !crate::hmr::is_watch_node(p))
        .collect();
    if !pruned.is_empty() {
        // Dropped deps nothing imports any more: the client runs their `hot.prune`
        // callbacks, stamped so a re-import re-runs them (Vite's handlePrunedModules).
        graph.stamp_pruned(&pruned, crate::hmr::hmr_now());
        let paths: Vec<String> = pruned.iter().map(|p| p.display().to_string()).collect();
        println!("oj: prune {paths:?}");
        let _ = state
            .reload_tx
            .send(serde_json::json!({ "type": "prune", "paths": paths }).to_string());
    }
    let hot = module.hot.as_ref();
    graph.set_self_accepting(
        Path::new(url),
        module.is_boundary || hot.is_some_and(|h| h.self_accept),
    );
    let accepted: Vec<PathBuf> = hot
        .map(|h| {
            h.deps
                .iter()
                .map(|d| PathBuf::from(d.split('?').next().unwrap_or(d)))
                .collect()
        })
        .unwrap_or_default();
    graph.set_accepted_deps(Path::new(url), &accepted);
    graph.set_accepted_exports(
        Path::new(url),
        hot.and_then(|h| h.accepted_exports.as_deref()),
    );
    // Borrowed all the way down: the graph compares in place and only the
    // changed case materializes, keeping the warm re-register heap-free.
    let bindings = module
        .import_bindings
        .iter()
        .filter(|(s, _)| s.starts_with('/') && !state.oj_paths.owns(s) && !is_worker_query(s))
        .map(|(s, names)| {
            (
                Path::new(s.split('?').next().unwrap_or(s)),
                names.as_slice(),
            )
        });
    graph.set_imported_bindings(Path::new(url), bindings);
}

pub(crate) fn compile_fs_deny(user: &[String]) -> Vec<(glob::Pattern, bool)> {
    const DEFAULTS: &[&str] = &[".env", ".env.*", "*.crt", "*.pem", "**/.git/**"];
    DEFAULTS
        .iter()
        .map(|s| s.to_string())
        .chain(user.iter().cloned())
        .flat_map(|p| expand_braces(&p))
        .filter_map(|p| {
            let base_only = !p.contains('/');
            glob::Pattern::new(&p).ok().map(|pat| (pat, base_only))
        })
        .collect()
}

/// Expands `{a,b}` groups (picomatch/Vite semantics); the `glob` crate has no
/// brace support, so Vite's default deny shape would match nothing.
pub(crate) fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let Some(close) = pattern[open..].find('}').map(|i| open + i) else {
        return vec![pattern.to_string()];
    };
    let (head, rest) = (&pattern[..open], &pattern[close + 1..]);
    pattern[open + 1..close]
        .split(',')
        .flat_map(|alt| expand_braces(&format!("{head}{alt}{rest}")))
        .collect()
}

pub(crate) fn path_is_denied(file: &Path, root: &Path, deny: &[(glob::Pattern, bool)]) -> bool {
    if deny.is_empty() {
        return false;
    }
    let rel = file.strip_prefix(root).unwrap_or(file);
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let abs_str = file.to_string_lossy().replace('\\', "/");
    let base = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The deny list is a security control: match case-insensitively so `.ENV` on a
    // case-insensitive filesystem cannot leak; a superset deny elsewhere is safe.
    let opts = glob::MatchOptions {
        case_sensitive: false,
        ..glob::MatchOptions::new()
    };
    for (pat, base_only) in deny {
        let hit = if *base_only {
            pat.matches_with(&base, opts)
        } else {
            pat.matches_with(&rel_str, opts) || pat.matches_with(&abs_str, opts)
        };
        if hit {
            return true;
        }
    }
    false
}

/// A url requested by a module import (Vite's `?import` marker, or the browser's
/// `sec-fetch-dest: script`) gets the JS-module form; anything else gets raw bytes.
/// The mark is read as Vite's `importQueryRE` reads it (`import` or `import=`),
/// the spelling the server strips before the hooks see the id.
pub(crate) fn wants_module_import(headers: &HeaderMap, query: Option<&str>) -> bool {
    query.is_some_and(|q| q.split('&').any(is_import_flag))
        || headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok()) == Some("script")
}

/// Vite's `importQueryRE` on one `key=value` of a query: the bare `import`
/// flag, with or without its `=`.
pub(crate) fn is_import_flag(kv: &str) -> bool {
    kv == "import" || kv == "import="
}

pub(crate) fn wants_raw_resource(headers: &HeaderMap) -> bool {
    matches!(
        headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok()),
        Some("style" | "image" | "font" | "audio" | "video" | "track" | "object" | "embed")
    )
}

/// A request whose `Accept` names `text/css`: a `<link rel="stylesheet">`
/// (`text/css,*/*;q=0.1`), never a module import (`*/*`). Vite's
/// transformMiddleware answers it with the stylesheet (`?direct`). Every
/// `Accept` line counts, as Node joins repeated ones into the value Vite reads.
pub(crate) fn accepts_css(headers: &HeaderMap) -> bool {
    headers
        .get_all(axum::http::header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|accept| accept.contains("text/css"))
}

// Assets that resolve to a URL-exporting module when imported from JS. svg is
// excluded: it routes through compile so svgr can componentize it.
pub fn is_importable_asset_ext(ext: &str) -> bool {
    oj_compiler::assets::is_asset_ext(ext) && !ext.eq_ignore_ascii_case("svg")
}

/// [`is_importable_asset_ext`] for a path or url (query ignored), or a file
/// the config's `assetsInclude` names (Vite's `config.assetsInclude(file)`).
pub fn is_importable_asset(root: &Path, path: &str) -> bool {
    oj_compiler::assets::clean_ext(path).is_some_and(is_importable_asset_ext)
        || oj_compiler::assets::is_included_asset(root, path)
}

/// `module.builtinModules` without the `node:` scheme, sorted for binary search.
const NODE_BUILTINS: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

// Node core modules get a browser-externalized stub (Vite parity). Pub: the Start
// host checks builtins before resolving on the SSR side, as Node itself does.
pub fn is_node_builtin(spec: &str) -> bool {
    // Vite's isNodeBuiltin: anything under the `node:` scheme is a builtin, plus
    // the scheme-less `module.builtinModules` names.
    if spec.starts_with("node:") {
        return true;
    }
    let base = spec.split('/').next().unwrap_or(spec);
    base.starts_with("_http_")
        || base.starts_with("_stream_")
        || base.starts_with("_tls_")
        || NODE_BUILTINS.binary_search(&base).is_ok()
}

// Vite's searchForWorkspaceRoot (see oj_resolver). `.git` is deliberately not
// a marker (would expose the whole repository over /@fs). Seeds
// server.fs.allow, matching Vite's default.
pub(crate) fn workspace_root(root: &Path) -> PathBuf {
    oj_resolver::workspace_root(root)
}

// Pre-resolve a module's static imports into a {spec: id|null} JSON map for the
// plugin transform, so per-import `this.resolve` is a local lookup, not an IPC
// round-trip (thousands per page for import-protection otherwise).
pub(crate) fn resolved_imports_json(
    resolver: &OjResolver,
    fs_allow: &Mutex<std::collections::HashSet<PathBuf>>,
    source: &str,
    file: &Path,
    client: Option<&ServerState>,
) -> String {
    let dir = file.parent().unwrap_or(file);
    let mut map = serde_json::Map::new();
    for spec in oj_compiler::imports(source, file) {
        // Builtins never resolve to a file; skip to avoid a resolver warning per
        // module. A plugin's this.resolve falls back to the host for these.
        if is_node_builtin(&spec) {
            continue;
        }
        let val = match resolver.resolve_from(file, &spec) {
            Ok(p) => {
                // If the transform keeps the import, the browser fetches it from
                // /@fs, so allow-list its package root now.
                if p.components().any(|c| c.as_os_str() == "node_modules") || !p.starts_with(dir) {
                    allow_root(fs_allow, package_root(&p));
                }
                let bare_client = client.filter(|_| is_bare_specifier(&spec));
                // While the dependency scan runs, a bare import is left to
                // `this.resolve`, which waits for it as tryOptimizedResolve
                // awaits `scanProcessing`.
                if bare_client.is_some_and(|state| state.optimized.scan_pending()) {
                    continue;
                }
                // As a client `this.resolve` outside a transform answers it.
                let optimized = bare_client.and_then(|state| optimized_dep_id(state, &spec));
                serde_json::Value::String(optimized.unwrap_or_else(|| p.display().to_string()))
            }
            Err(_) => serde_json::Value::Null,
        };
        map.insert(spec, val);
    }
    serde_json::Value::Object(map).to_string()
}

/// Warn once per distinct message (Vite's deduping logger); a stable per-file
/// condition would otherwise re-warn on every recompile.
pub(crate) fn warn_interop_once(msg: String) {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    if seen.lock().unwrap().insert(msg.clone()) {
        eprintln!("oj: warning: {msg}");
    }
}

/// How an optimized dep that needs interop is read: its pre-bundle exports
/// module.exports as `default`; the named-export facade of a react-family
/// dep is oj's own module, with `__cjs_exports`.
fn dep_target(meta: optimize::DepMeta) -> InteropTarget {
    let kind = if meta.file.ends_with("__oj_named.mjs") {
        InteropKind::Served
    } else {
        InteropKind::PreBundle
    };
    InteropTarget::new(meta.url, kind)
}

pub(crate) fn interop_node_builtins(source: &str, file: &Path) -> Option<String> {
    if !source.contains("node:") {
        return None;
    }
    oj_compiler::interop::rewrite_cjs_interop(source, file, &|spec| {
        is_node_builtin(spec).then(|| {
            InteropTarget::new(
                format!("/@id/{}", hex_encode(spec)),
                InteropKind::BrowserExternal,
            )
        })
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn modified_since_counts_the_racy_seconds_before_the_compile() {
        let dir = std::env::temp_dir().join(format!("oj-racy-mtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("side.txt");
        std::fs::write(&file, b"x").unwrap();
        let now = std::time::SystemTime::now();
        let set = |ago: std::time::Duration, back: bool| {
            let at = if back { now - ago } else { now + ago };
            std::fs::File::open(&file)
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        let s = std::time::Duration::from_secs;
        let whole = |t: std::time::SystemTime| {
            let secs = t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            std::time::SystemTime::UNIX_EPOCH + s(secs)
        };
        let at = |t: std::time::SystemTime| {
            std::fs::File::open(&file).unwrap().set_modified(t).unwrap();
        };
        set(s(10), true);
        assert!(!super::modified_since(&file, now), "an old file is settled");
        // A fine-grained stamp just before the compile: settled (a fresh
        // checkout is written moments before its first boot).
        let fine = now - std::time::Duration::from_millis(300);
        assert!(
            fine.duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
                != 0
        );
        at(fine);
        assert!(
            !super::modified_since(&file, now),
            "nanoseconds compare exactly"
        );
        // A stamp the coarse file-time clock put just below the compile's
        // start: racy.
        at(now - std::time::Duration::from_micros(500));
        assert!(
            super::modified_since(&file, now),
            "within the clock's lag is racy"
        );
        at(whole(now - s(1)));
        assert!(
            super::modified_since(&file, now),
            "a whole-second stamp in the second before the compile is racy"
        );
        at(whole(now - s(10)));
        assert!(
            !super::modified_since(&file, now),
            "an old whole-second stamp is settled"
        );
        set(s(0), false);
        assert!(super::modified_since(&file, now), "at the compile's start");
        set(s(5), false);
        assert!(super::modified_since(&file, now), "after it");
        assert!(
            !super::modified_since(&dir.join("missing.txt"), now),
            "a missing file is not a racy write"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::{for_url_variants, graph_url, import_node, sheet_url};
    use std::path::PathBuf;

    #[test]
    fn a_sheets_direct_request_shares_its_graph_node() {
        assert_eq!(graph_url("/src/a.scss?direct"), "/src/a.scss");
        // An `?inline` module is a node of its own, as in Vite.
        assert_eq!(graph_url("/src/a.scss?inline"), "/src/a.scss?inline");
        assert_eq!(sheet_url("/src/a.scss?inline"), "/src/a.scss");
        assert_eq!(graph_url("/src/a.scss"), "/src/a.scss");
        assert_eq!(
            import_node("/src/a.scss?inline"),
            PathBuf::from("/src/a.scss?inline")
        );
        assert_eq!(
            import_node("/src/a.scss?t=1&inline"),
            PathBuf::from("/src/a.scss?inline")
        );
        assert_eq!(
            import_node("/src/a.scss?import"),
            PathBuf::from("/src/a.scss")
        );
        assert_eq!(
            import_node("/src/a.png?inline"),
            PathBuf::from("/src/a.png")
        );
        // Other queries are modules of their own in the graph too.
        assert_eq!(
            graph_url("/index.html?html-proxy&direct&index=0.css"),
            "/index.html?html-proxy&direct&index=0.css"
        );
        assert_eq!(graph_url("/src/a.ts?tsr-split=x"), "/src/a.ts?tsr-split=x");
        let mut variants = Vec::new();
        for_url_variants("/src/a.scss", |url| {
            assert_eq!(sheet_url(url), "/src/a.scss", "{url}");
            variants.push(url.to_string());
        });
        assert_eq!(
            variants,
            ["/src/a.scss", "/src/a.scss?direct", "/src/a.scss?inline"]
        );
    }

    #[test]
    fn node_builtins_sorted_for_binary_search() {
        assert!(super::NODE_BUILTINS.windows(2).all(|w| w[0] < w[1]));
        assert!(super::is_node_builtin("fs/promises"));
        assert!(super::is_node_builtin("_stream_readable"));
        assert!(!super::is_node_builtin("react"));
    }
}
