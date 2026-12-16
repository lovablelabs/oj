// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Module loading for the engine: Node.js resolution semantics (bare
//! specifiers from the app's node_modules, `node:` builtins) plus on-the-fly
//! CJS-to-ESM translation for CommonJS packages, backed by deno_resolver's
//! byonm ("bring your own node_modules") machinery.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use deno_core::futures::FutureExt;
use deno_core::url::Url;
use deno_core::FastString;
use deno_core::ModuleLoadResponse;
use deno_core::ModuleLoader;
use deno_core::ModuleSource;
use deno_core::ModuleSourceCode;
use deno_core::ModuleSpecifier;
use deno_core::ModuleType;
use deno_core::RequestedModuleType;
use deno_core::ResolutionKind;
use deno_error::JsErrorBox;
use deno_media_type::MediaType;
use deno_resolver::cjs::CjsTrackerRc;
use deno_resolver::loader::DenoNpmModuleLoaderRc;
use deno_resolver::loader::LoadedModuleSource;
use deno_resolver::npm::DenoInNpmPackageChecker;
use deno_resolver::npm::NpmResolver;
use deno_runtime::code_cache::CodeCache;
use deno_runtime::code_cache::CodeCacheType;
use deno_runtime::deno_node::NodeRequireLoader;
use deno_runtime::deno_permissions::PermissionsContainer;
use node_resolver::errors::PackageJsonLoadError;
use node_resolver::DenoIsBuiltInNodeModuleChecker;
use node_resolver::NodeResolutionKind;
use node_resolver::ResolutionMode;

use crate::code_cache::FsCodeCache;
use crate::host::HostModuleType;
use crate::host::HostResolved;
use crate::host::ModuleHost as HostLink;

/// The engine runs against the real filesystem only.
pub(crate) type Sys = sys_traits::impls::RealSys;

pub(crate) type EngineNodeResolver = node_resolver::NodeResolverRc<
    DenoInNpmPackageChecker,
    DenoIsBuiltInNodeModuleChecker,
    NpmResolver<Sys>,
    Sys,
>;

pub(crate) struct EngineModuleLoader {
    pub pending_imports: PendingImports,
    pub node_resolver: EngineNodeResolver,
    pub npm_module_loader: DenoNpmModuleLoaderRc<Sys>,
    /// A synthetic file identity directly in the root: the referrer for
    /// Node resolution when the real referrer is not a file (a host's
    /// virtual module importing a bare npm specifier resolves from the app
    /// root, like the app itself would). byonm walks up from the referrer
    /// file's directory, so the app root's own node_modules is the first
    /// stop.
    pub virtual_referrer: Url,
    /// When set, the host is consulted before byonm: it sees every import
    /// except absolute `file:`/`node:`/`data:`/`blob:` URLs on resolve, and
    /// every module fetch except `node:` builtins on load.
    pub host: Option<HostLink>,
    /// Persistent V8 code cache for on-disk modules (see
    /// [`crate::EngineConfig::code_cache_dir`]). Host-served modules are
    /// never cached: they are virtual and change within a session.
    pub code_cache: Option<Arc<FsCodeCache>>,
    /// The packages oj stands in for on this engine (see [`crate::StandIns`]).
    pub stand_ins: crate::StandIns,
}

// deno_core registers a dynamically imported module once its load completes
// and dedupes a second import on the module map only then, so every import()
// of a module started before the first one registered ran the whole load
// itself: the read, the CJS analysis (an swc parse on a blocking thread) and
// a translated copy, N times over. A plugin importing TypeScript per file
// exhausted RAM. Overlapping loads of one specifier share the first read.
#[derive(Clone, Default)]
pub(crate) struct PendingImports(Rc<RefCell<HashMap<Url, Weak<PendingImport>>>>);

struct PendingImport {
    specifier: Url,
    imports: PendingImports,
    source: tokio::sync::Mutex<Option<(Url, ModuleSource)>>,
}

impl PendingImports {
    fn join(&self, specifier: &Url) -> Rc<PendingImport> {
        let mut imports = self.0.borrow_mut();
        if let Some(active) = imports.get(specifier).and_then(Weak::upgrade) {
            return active;
        }
        let active = Rc::new(PendingImport {
            specifier: specifier.clone(),
            imports: self.clone(),
            source: Default::default(),
        });
        imports.insert(specifier.clone(), Rc::downgrade(&active));
        active
    }
}

impl Drop for PendingImport {
    fn drop(&mut self) {
        self.imports.0.borrow_mut().remove(&self.specifier);
    }
}

impl PendingImport {
    async fn load<'a>(
        self: Rc<Self>,
        read: impl Future<Output = Result<(Cow<'a, Url>, ModuleSource), JsErrorBox>>,
    ) -> Result<ModuleSource, JsErrorBox> {
        let mut slot = self.source.lock().await;
        let (found, source) = match slot.as_mut() {
            Some(cached) => cached,
            None => {
                let (found, source) = read.await?;
                // deno_core starts the loads of the imports queued behind
                // this one only once this future returns Pending or
                // completes, and a read that never parks (a warm analysis
                // cache) completes in its first poll: every queued import
                // would then start its own read, each thrown away at
                // registration. One turn of the event loop lets them join
                // this entry first.
                tokio::task::yield_now().await;
                if Rc::strong_count(&self) == 1 {
                    return Ok(source);
                }
                slot.insert((found.into_owned(), source))
            }
        };
        Ok(ModuleSource::new_with_redirect(
            source.module_type.clone(),
            source.cheap_copy_code(),
            &self.specifier,
            found,
            source.code_cache.take(),
        ))
    }
}

impl EngineModuleLoader {
    fn node_resolve(&self, specifier: &str, referrer: &str) -> Result<ModuleSpecifier, JsErrorBox> {
        let parsed = Url::parse(referrer)
            .map_err(|e| JsErrorBox::type_error(format!("invalid referrer \"{referrer}\": {e}")))?;
        let referrer_url = if parsed.scheme() == "file" {
            &parsed
        } else {
            &self.virtual_referrer
        };
        self.node_resolver
            .resolve(
                specifier,
                referrer_url,
                ResolutionMode::Import,
                NodeResolutionKind::Execution,
            )
            .and_then(|resolution| resolution.into_url())
            .map_err(JsErrorBox::from_err)
    }
}

impl ModuleLoader for EngineModuleLoader {
    fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        _kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, JsErrorBox> {
        // Absolute URLs pass through. `node:` builtins live in the snapshot's
        // module map (registered by the deno_node extension), so returning the
        // URL as-is is all that is needed for them.
        if let Ok(url) = Url::parse(specifier) {
            if matches!(url.scheme(), "file" | "node" | "data" | "blob") {
                return Ok(url);
            }
        }
        if let Some(host) = &self.host {
            // Synchronous seam over an async host: the future runs on the main
            // runtime while this isolate thread parks on the reply.
            match host
                .resolve_blocking(referrer, specifier)
                .map_err(JsErrorBox::generic)?
            {
                Some(HostResolved::Url(url)) => {
                    return Url::parse(&url).map_err(|e| {
                        JsErrorBox::type_error(format!(
                            "module host returned an invalid URL \"{url}\": {e}"
                        ))
                    });
                }
                Some(HostResolved::External(spec)) => {
                    return self.node_resolve(&spec, referrer);
                }
                None => {
                    // Not the host's module, but already an absolute URL (a
                    // host-scheme specifier the host chose not to re-resolve,
                    // e.g. the root of a dynamic import): pass it through to
                    // load, which consults the host again.
                    if let Ok(url) = Url::parse(specifier) {
                        if url.scheme().len() > 1 {
                            return Ok(url);
                        }
                    }
                }
            }
        }
        self.node_resolve(specifier, referrer)
    }

    fn load(
        &self,
        module_specifier: &ModuleSpecifier,
        maybe_referrer: Option<&deno_core::ModuleLoadReferrer>,
        options: deno_core::ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        let specifier = module_specifier.clone();
        let host = self.host.clone();
        let loader = self.npm_module_loader.clone();
        let referrer = maybe_referrer.map(|r| r.specifier.clone());
        let requested = options.requested_module_type;
        let code_cache = self.code_cache.clone();
        // A package oj stands in for: its own code never runs in the engine.
        if let Some(code) = deno_path_util::url_to_file_path(&specifier)
            .ok()
            .and_then(|path| {
                crate::stand_ins::source_for(
                    &path.to_string_lossy(),
                    crate::stand_ins::Format::Esm,
                    &self.stand_ins,
                )
            })
        {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(code.into()),
                &specifier,
                None,
            )));
        }
        let pending = (options.is_dynamic_import
            && !options.is_synchronous
            && specifier.scheme() == "file"
            && matches!(requested, RequestedModuleType::None))
        .then(|| self.pending_imports.join(&specifier));
        ModuleLoadResponse::Async(
            async move {
                if let Some(host) = &host {
                    if specifier.scheme() != "node" {
                        let requested_json = matches!(requested, RequestedModuleType::Json);
                        if let Some(module) = host
                            .load(specifier.as_str(), requested_json)
                            .await
                            .map_err(JsErrorBox::generic)?
                        {
                            let module_type = match module.module_type {
                                HostModuleType::JavaScript => ModuleType::JavaScript,
                                HostModuleType::Json => ModuleType::Json,
                            };
                            return Ok(ModuleSource::new(
                                module_type,
                                ModuleSourceCode::String(module.code.into()),
                                &specifier,
                                None,
                            ));
                        }
                    }
                }
                if specifier.scheme() != "file" {
                    return Err(JsErrorBox::type_error(format!(
                        "oj_js cannot load modules with scheme \"{}\"",
                        specifier.scheme()
                    )));
                }
                let read = async {
                    let requested_dr = as_deno_resolver_requested_module_type(&requested);
                    let loaded = loader
                        .load(
                            Cow::Borrowed(&specifier),
                            referrer.as_ref(),
                            &requested_dr,
                            None,
                        )
                        .await
                        .map_err(JsErrorBox::from_err)?;
                    let loaded = with_dropped_cjs_names(loaded);
                    let loaded = with_source_patches(loaded);
                    let module_type =
                        module_type_from_media_and_requested_type(loaded.media_type, &requested);
                    // ESM code cache: keyed by the FOUND specifier — that is the
                    // one deno_core hands back to `code_cache_ready` once the
                    // compiled bytecode exists. The hash rides along, so get and
                    // put always agree on it.
                    let cache_info = match &code_cache {
                        Some(cache) if module_type == ModuleType::JavaScript => {
                            let hash = FsCodeCache::source_hash(loaded.source.as_bytes());
                            let data = cache
                                .get(&loaded.specifier, CodeCacheType::EsModule, hash)
                                .map(Cow::Owned);
                            // No info on a consume-only miss: deno_core then
                            // never serializes a cache for it.
                            (data.is_some() || cache.produces())
                                .then_some(deno_core::SourceCodeCacheInfo { hash, data })
                        }
                        _ => None,
                    };
                    let source = ModuleSource::new_with_redirect(
                        module_type,
                        loaded_module_source_to_module_source_code(loaded.source),
                        &specifier,
                        &loaded.specifier,
                        cache_info,
                    );
                    Ok((loaded.specifier, source))
                };
                match pending {
                    Some(active) => active.load(read).await,
                    None => read.await.map(|(_, source)| source),
                }
            }
            .boxed_local(),
        )
    }

    /// For source maps whose `sources` are relative names: the mapped frame
    /// only replaces the compiled specifier when the original file exists
    /// (deno_core's guard against maps that name undistributed sources).
    fn source_map_source_exists(&self, source_url: &str) -> Option<bool> {
        let url = Url::parse(source_url).ok()?;
        let path = deno_path_util::url_to_file_path(&url).ok()?;
        Some(path.is_file())
    }

    /// Persists freshly compiled bytecode for both loader-riding compile
    /// paths (`load`'s ESM info, `get_code_cache`'s ext scripts); `hash` is
    /// the supplier's source hash, so get and put always agree on it.
    fn code_cache_ready(
        &self,
        module_specifier: ModuleSpecifier,
        hash: u64,
        code_cache: &[u8],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
        if let Some(cache) = &self.code_cache {
            cache.put(&module_specifier, CodeCacheType::EsModule, hash, code_cache);
        }
        Box::pin(async {})
    }

    /// Residual lazy ext scripts (`ext:` sources compiled during bootstrap,
    /// outside `load`): hand back the stored bytecode, or just the source
    /// hash so the fresh compile lands in `code_cache_ready`.
    fn get_code_cache(
        &self,
        specifier: &ModuleSpecifier,
        source: &str,
    ) -> Option<deno_core::SourceCodeCacheInfo> {
        let cache = self.code_cache.as_ref()?;
        let hash = FsCodeCache::source_hash(source.as_bytes());
        let data = cache
            .get(specifier, CodeCacheType::EsModule, hash)
            .map(Cow::Owned);
        (data.is_some() || cache.produces())
            .then_some(deno_core::SourceCodeCacheInfo { data, hash })
    }
}

pub(crate) struct EngineRequireLoader {
    pub cjs_tracker: CjsTrackerRc<DenoInNpmPackageChecker, Sys>,
    pub sys: Sys,
    /// The packages oj stands in for on this engine (see [`crate::StandIns`]).
    pub stand_ins: crate::StandIns,
}

impl NodeRequireLoader for EngineRequireLoader {
    fn ensure_read_permission<'a>(
        &self,
        _permissions: &mut PermissionsContainer,
        path: Cow<'a, Path>,
    ) -> Result<Cow<'a, Path>, JsErrorBox> {
        // The engine runs trusted, oj-owned scripts with allow-all permissions.
        Ok(path)
    }

    fn load_text_file_lossy(&self, path: &Path) -> Result<FastString, JsErrorBox> {
        use sys_traits::FsRead;
        // A package oj stands in for, `require()`d: its own code never runs.
        if let Some(code) = crate::stand_ins::source_for(
            &path.to_string_lossy(),
            crate::stand_ins::Format::CommonJs,
            &self.stand_ins,
        ) {
            return Ok(code.into());
        }
        let text = self
            .sys
            .fs_read_to_string_lossy(path)
            .map_err(JsErrorBox::from_err)?;
        Ok(match text {
            Cow::Borrowed(text) => FastString::from_static(text),
            Cow::Owned(text) => text.into(),
        })
    }

    fn is_maybe_cjs(&self, specifier: &Url) -> Result<bool, PackageJsonLoadError> {
        self.cjs_tracker
            .is_maybe_cjs(specifier, MediaType::from_specifier(specifier))
    }

    fn is_maybe_cjs_from_require(&self, specifier: &Url) -> Result<bool, PackageJsonLoadError> {
        self.cjs_tracker
            .is_maybe_cjs_from_require(specifier, MediaType::from_specifier(specifier))
    }
}

// The three helpers below mirror deno_lib's loader glue (MIT licensed), which
// is the piece of the denort assembly that is not reusable from the published
// crates without dragging in the rest of deno_lib.

fn module_type_from_media_and_requested_type(
    media_type: MediaType,
    requested_module_type: &RequestedModuleType,
) -> ModuleType {
    match requested_module_type {
        RequestedModuleType::Text => ModuleType::Text,
        RequestedModuleType::Bytes => ModuleType::Bytes,
        RequestedModuleType::Other(kind) => ModuleType::Other(kind.clone()),
        RequestedModuleType::None | RequestedModuleType::Json => match media_type {
            MediaType::Json => ModuleType::Json,
            MediaType::Wasm => ModuleType::Wasm,
            _ => ModuleType::JavaScript,
        },
    }
}

/// A CommonJS file's ES wrapper (the one text source the npm loader
/// returns), given the names its export analysis dropped and Node keeps:
/// see [`crate::cjs_names`].
fn with_dropped_cjs_names(
    mut loaded: deno_resolver::loader::LoadedModule<'_>,
) -> deno_resolver::loader::LoadedModule<'_> {
    let LoadedModuleSource::String(wrapper) = &loaded.source else {
        return loaded;
    };
    // The translation's wrapper, by the line every one starts with: an ES
    // module returned as text is not one.
    if !wrapper.starts_with(crate::cjs_names::WRAPPER_FIRST_LINE) {
        return loaded;
    }
    let Some(source) = deno_path_util::url_to_file_path(&loaded.specifier)
        .ok()
        .and_then(|path| std::fs::read(path).ok())
    else {
        return loaded;
    };
    let names =
        crate::cjs_names::dropped_names(&String::from_utf8_lossy(&source), wrapper.as_ref());
    if !names.is_empty() {
        loaded.source = LoadedModuleSource::String(
            crate::cjs_names::with_names(wrapper.as_ref(), &names).into(),
        );
    }
    loaded
}

/// A module of a package oj patches one expression of ([`crate::source_patches`]).
fn with_source_patches(
    mut loaded: deno_resolver::loader::LoadedModule<'_>,
) -> deno_resolver::loader::LoadedModule<'_> {
    let text: Cow<'_, str> = match &loaded.source {
        LoadedModuleSource::String(text) => Cow::Borrowed(text.as_ref()),
        LoadedModuleSource::ArcStr(text) => Cow::Borrowed(text.as_ref()),
        LoadedModuleSource::ArcBytes(bytes) => String::from_utf8_lossy(bytes),
        LoadedModuleSource::Bytes(bytes) => String::from_utf8_lossy(bytes),
    };
    if let Some(patched) = crate::source_patches::patched(&loaded.specifier, &text) {
        loaded.source = LoadedModuleSource::String(patched.into());
    }
    loaded
}

fn loaded_module_source_to_module_source_code(source: LoadedModuleSource) -> ModuleSourceCode {
    match source {
        LoadedModuleSource::ArcStr(text) => ModuleSourceCode::String(text.into()),
        LoadedModuleSource::ArcBytes(bytes) => ModuleSourceCode::Bytes(bytes.into()),
        LoadedModuleSource::String(text) => match text {
            Cow::Borrowed(text) => ModuleSourceCode::String(FastString::from_static(text)),
            Cow::Owned(text) => ModuleSourceCode::String(text.into()),
        },
        LoadedModuleSource::Bytes(bytes) => match bytes {
            Cow::Borrowed(bytes) => ModuleSourceCode::Bytes(bytes.into()),
            Cow::Owned(bytes) => ModuleSourceCode::Bytes(bytes.into_boxed_slice().into()),
        },
    }
}

fn as_deno_resolver_requested_module_type(
    value: &RequestedModuleType,
) -> deno_resolver::loader::RequestedModuleType<'_> {
    match value {
        RequestedModuleType::None => deno_resolver::loader::RequestedModuleType::None,
        RequestedModuleType::Json => deno_resolver::loader::RequestedModuleType::Json,
        RequestedModuleType::Text => deno_resolver::loader::RequestedModuleType::Text,
        RequestedModuleType::Bytes => deno_resolver::loader::RequestedModuleType::Bytes,
        RequestedModuleType::Other(text) => deno_resolver::loader::RequestedModuleType::Other(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn module<'a>(url: &'a Url, text: &str) -> (Cow<'a, Url>, ModuleSource) {
        let code = ModuleSourceCode::String(text.to_owned().into());
        (
            Cow::Borrowed(url),
            ModuleSource::new(ModuleType::JavaScript, code, url, None),
        )
    }

    #[tokio::test]
    async fn concurrent_imports_translate_one_source_without_caching_later_reads() {
        let imports = PendingImports::default();
        let url = Url::parse("file:///app/node_modules/typescript/lib/typescript.js").unwrap();
        let reads = Cell::new(0);
        let read = || async {
            reads.set(reads.get() + 1);
            tokio::task::yield_now().await;
            Ok(module(&url, "first"))
        };
        let results =
            futures_util::future::join_all((0..32).map(|_| imports.join(&url).load(read()))).await;
        assert_eq!(reads.get(), 1);
        for result in results {
            assert_eq!(result.unwrap().code.as_bytes(), b"first");
        }
        assert!(imports.0.borrow().is_empty());
        let fresh = imports
            .join(&url)
            .load(async { Ok(module(&url, "second")) })
            .await
            .unwrap();
        assert_eq!(fresh.code.as_bytes(), b"second");
    }

    #[tokio::test]
    async fn failed_and_cancelled_imports_do_not_poison_waiters() {
        let imports = PendingImports::default();
        let url = Url::parse("file:///app/retry.cjs").unwrap();
        let waiter = imports.join(&url);
        {
            let mut first = Box::pin(imports.join(&url).load(std::future::pending()));
            assert!(first.as_mut().now_or_never().is_none());
        }
        let failed = imports
            .join(&url)
            .load(async { Err(JsErrorBox::generic("missing")) })
            .await;
        assert!(failed.is_err());
        let source = waiter
            .load(async { Ok(module(&url, "retry")) })
            .await
            .unwrap();
        assert_eq!(source.code.as_bytes(), b"retry");
        assert!(imports.0.borrow().is_empty());
    }

    type Load = std::pin::Pin<Box<dyn Future<Output = Result<ModuleSource, JsErrorBox>>>>;

    /// A root with one plain module, `shared.mjs`, and the engine's loader
    /// over it.
    fn file_loader(text: &str) -> (tempfile::TempDir, Rc<EngineModuleLoader>, Url) {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("shared.mjs");
        std::fs::write(&file, text).unwrap();
        let loader = crate::worker::engine_loaders(root.path(), None, None, Default::default())
            .unwrap()
            .module_loader;
        let specifier = deno_path_util::url_from_file_path(&file).unwrap();
        (root, loader, specifier)
    }

    /// The load deno_core issues for a dynamic import's root.
    fn dynamic_load(loader: &EngineModuleLoader, specifier: &Url) -> Load {
        let options = deno_core::ModuleLoadOptions {
            is_dynamic_import: true,
            is_synchronous: false,
            requested_module_type: RequestedModuleType::None,
        };
        match loader.load(specifier, None, options) {
            ModuleLoadResponse::Async(load) => load,
            ModuleLoadResponse::Sync(_) => panic!("a file is read asynchronously"),
        }
    }

    // The loader over a real file, as deno_core drives it: the overlapping
    // loads all carry the text the first read found, a load after them reads
    // the file again.
    #[tokio::test]
    async fn overlapping_dynamic_loads_of_one_file_share_the_first_read() {
        let (root, loader, specifier) = file_loader("export default \"first\";");
        let mut loads: Vec<_> = (0..32).map(|_| dynamic_load(&loader, &specifier)).collect();
        let first = loads.remove(0).await.unwrap();
        assert_eq!(first.code.as_bytes(), b"export default \"first\";");
        std::fs::write(root.path().join("shared.mjs"), "export default \"second\";").unwrap();
        for load in loads {
            assert_eq!(
                load.await.unwrap().code.as_bytes(),
                b"export default \"first\";"
            );
        }
        let fresh = dynamic_load(&loader, &specifier).await.unwrap();
        assert_eq!(fresh.code.as_bytes(), b"export default \"second\";");
    }

    // deno_core starts a queued import's load only once the load ahead of it
    // returns Pending or completes, and the read of a plain file never
    // parks: the turn the first load gives the event loop after its read is
    // what lets the queued loads join it instead of reading for themselves.
    #[tokio::test]
    async fn loads_queued_behind_a_read_that_never_parks_join_it() {
        let (root, loader, specifier) = file_loader("export default \"first\";");
        let mut first = dynamic_load(&loader, &specifier);
        assert!(
            first.as_mut().now_or_never().is_none(),
            "the first load gives the event loop a turn after its read"
        );
        std::fs::write(root.path().join("shared.mjs"), "export default \"second\";").unwrap();
        let queued: Vec<_> = (0..3).map(|_| dynamic_load(&loader, &specifier)).collect();
        assert_eq!(
            first.await.unwrap().code.as_bytes(),
            b"export default \"first\";"
        );
        for load in queued {
            assert_eq!(
                load.await.unwrap().code.as_bytes(),
                b"export default \"first\";"
            );
        }
    }
}
