// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Module resolution for oj: oxc_resolver configured the way Vite resolves
//! (extensions, mainFields, conditions, aliases, tsconfig paths), plus the Vite
//! behaviors oxc does not have (dedupe, exports-first directory entries).

pub mod alias;
mod defaults;
mod exports;
mod settings;
mod spec;
mod tsconfig_paths;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use oxc_resolver::{ResolveOptions, Resolver, TsconfigDiscovery};

pub use defaults::{
    default_extension_alias, default_extensions, default_main_fields, default_server_main_fields,
    rolldown_conditions, with_main_fallback,
};
use exports::{directory_entry, DirectoryEntry};
pub use settings::ResolveSettings;
pub use spec::package_name;
pub use tsconfig_paths::{TsconfigError, TsconfigPaths};

pub struct OjResolver {
    /// oxc with tsconfig `paths`, without `resolve.alias` (applied first,
    /// by `resolve`).
    inner: Resolver,
    /// `inner` without tsconfig `paths`: plain resolution (Vite's dev
    /// server with no `paths` step, `tryNodeResolve`).
    no_paths: Resolver,
    /// Finds and parses the importer's nearest tsconfig, references
    /// included, for the mapping rolldown's own resolver makes.
    tsconfigs: Resolver,
    /// Vite 8's own resolver with `resolve.tsconfigPaths`: the tsconfig that
    /// owns each importer (or the one Vite's `tsconfig` option names).
    native: Resolver,
    /// How the app's Vite applies tsconfig `paths`.
    tsconfig_paths: TsconfigPaths,
    /// oj standing in for vite-tsconfig-paths ([`TsconfigPaths::PluginStandIn`]),
    /// its projects shared with the `require` variant.
    stand_in: std::sync::Arc<tsconfig_paths::StandIn>,
    /// `resolve.alias` in the written order, a RegExp find compiled once.
    /// They go before tsconfig `paths`: Vite's alias plugin runs ahead of
    /// every resolver plugin.
    aliases: Vec<alias::Alias>,
    root: PathBuf,
    /// `root/tsconfig.json`, which every resolve with `paths` asks after.
    root_tsconfig: PathBuf,
    /// `resolve.dedupe` package names.
    dedupe: HashSet<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("cannot resolve '{specifier}' from '{importer}': {reason}")]
pub struct ResolveFailure {
    pub specifier: String,
    pub importer: PathBuf,
    pub reason: String,
    /// The package maps this specifier to `false` (a `browser` field entry or a
    /// `replacement: false` alias): serve an empty stub, not a 404.
    pub ignored: bool,
}

impl OjResolver {
    pub fn new(root: &Path) -> Self {
        Self::with_conditions(
            root,
            &["browser", "import", "module", "development", "default"].map(String::from),
        )
    }

    pub fn with_conditions(root: &Path, conditions: &[String]) -> Self {
        Self::with_options(root, conditions, &[], &[])
    }

    pub fn with_options(
        root: &Path,
        conditions: &[String],
        alias: &[(String, String)],
        dedupe: &[String],
    ) -> Self {
        Self::with_settings(
            root,
            ResolveSettings {
                conditions: conditions.to_vec(),
                alias: alias.to_vec(),
                dedupe: dedupe.to_vec(),
                ..ResolveSettings::default()
            },
        )
    }

    pub fn with_settings(root: &Path, settings: ResolveSettings) -> Self {
        let options = settings::resolve_options(root, &settings);
        let inner = Resolver::new(options.clone());
        let no_paths = inner.clone_with_options(ResolveOptions {
            tsconfig: None,
            ..options.clone()
        });
        let tsconfigs = inner.clone_with_options(ResolveOptions {
            tsconfig: Some(TsconfigDiscovery::Auto),
            ..options.clone()
        });
        let native = inner.clone_with_options(ResolveOptions {
            tsconfig: Some(settings::native_tsconfig(&settings)),
            ..options
        });
        Self {
            inner,
            no_paths,
            tsconfigs,
            native,
            aliases: settings::aliases(root, &settings.alias)
                .iter()
                .map(|(find, replacement)| alias::Alias::new(find, replacement))
                .collect(),
            tsconfig_paths: settings.tsconfig_paths,
            stand_in: tsconfig_paths::StandIn::shared(root, settings.tsconfig_projects.as_deref()),
            root: root.to_path_buf(),
            root_tsconfig: root.join("tsconfig.json"),
            dedupe: settings.dedupe.into_iter().collect(),
        }
    }

    /// The resolver for `require()` specifiers: Vite's `getConditions` swaps
    /// `import` for `require` for a requirer, so a dual package hands its CJS
    /// build to a CJS dep. Everything else, the fs cache included, is shared.
    pub fn require_variant(&self) -> Self {
        let mut options = self.inner.options().clone();
        for c in options.condition_names.iter_mut() {
            if c == "import" {
                *c = "require".to_string();
            }
        }
        let no_paths = self.inner.clone_with_options(ResolveOptions {
            tsconfig: None,
            ..options.clone()
        });
        let tsconfigs = self.tsconfigs.clone_with_options(ResolveOptions {
            tsconfig: Some(TsconfigDiscovery::Auto),
            ..options.clone()
        });
        let native = self.native.clone_with_options(ResolveOptions {
            tsconfig: self.native.options().tsconfig.clone(),
            ..options.clone()
        });
        Self {
            inner: self.inner.clone_with_options(options),
            no_paths,
            tsconfigs,
            native,
            aliases: self.aliases.clone(),
            tsconfig_paths: self.tsconfig_paths,
            stand_in: std::sync::Arc::clone(&self.stand_in),
            root: self.root.clone(),
            root_tsconfig: self.root_tsconfig.clone(),
            dedupe: self.dedupe.clone(),
        }
    }

    fn should_dedupe(&self, specifier: &str) -> bool {
        dedupes(&self.dedupe, specifier)
    }

    /// Drops the fs cache. Misses are cached like hits, so a file created after
    /// a failed lookup stays unresolvable until this runs. The projects oj
    /// discovered standing in for vite-tsconfig-paths go too, for every
    /// resolver of the root ([`Self::clear_cache_for`] keeps them for a
    /// change that cannot reach them).
    pub fn clear_cache(&self) {
        self.inner.clear_cache();
        // The shared discovery is this resolver's to drop only where it
        // reads it: a resolver of another mode never loads it, and a plugin
        // host's clear must not cost the stand-in resolvers of the root
        // their projects.
        if self.stands_in() {
            self.stand_in.clear();
        }
    }

    /// [`Self::clear_cache`] for the files `changed` (created, removed or
    /// edited): the fs cache goes always; the projects oj discovered
    /// standing in for vite-tsconfig-paths ([`TsconfigPaths::PluginStandIn`]),
    /// which every resolver of the root shares and whose discovery walks
    /// the workspace and parses every config, only for a change that can
    /// reach them, as Vite's own tsconfig watch judges one: a
    /// `tsconfig*.json` or `jsconfig*.json` by name, a file the plugin's
    /// `projects` option names, a file the discovery read or looked for (a
    /// base an `extends` leads to, a reference), or a directory holding one.
    /// Whether the projects went: when they did, the stand-in reads the
    /// configs again on the next import, and the line about the ones it
    /// drops ([`Self::tsconfig_errors`]) is due again.
    pub fn clear_cache_for<'a>(&self, changed: impl IntoIterator<Item = &'a Path>) -> bool {
        self.inner.clear_cache();
        let affected = self.stands_in()
            && changed
                .into_iter()
                .any(|path| self.stand_in.affected_by(path));
        if affected {
            self.stand_in.clear();
        }
        affected
    }

    /// Whether oj stands in for vite-tsconfig-paths.
    fn stands_in(&self) -> bool {
        matches!(
            self.tsconfig_paths,
            TsconfigPaths::PluginStandIn | TsconfigPaths::PluginStandInNative
        )
    }

    /// The config files oj standing in for vite-tsconfig-paths
    /// ([`TsconfigPaths::PluginStandIn`]) read and dropped, as the plugin
    /// drops one tsconfck cannot parse: one per file, with the cause, read
    /// now when the stand-in has not read them yet (or not since
    /// [`Self::clear_cache`]). Empty where no stand-in runs.
    pub fn tsconfig_errors(&self) -> Vec<TsconfigError> {
        if !self.stands_in() {
            return Vec::new();
        }
        self.stand_in.errors(&self.no_paths)
    }

    /// [`Self::tsconfig_errors`] for the line the dev server prints: each
    /// failure once per discovery, whichever resolver of the root asks first
    /// (several are built per server, each reporting after its construction;
    /// the plugin logs a parse failure once), and again once a config change
    /// drops the discovery. Empty where no stand-in runs.
    pub fn unreported_tsconfig_errors(&self) -> Vec<TsconfigError> {
        if !self.stands_in() {
            return Vec::new();
        }
        self.stand_in.unreported_errors(&self.no_paths)
    }

    /// The first `resolve.alias` entry's rewrite of `specifier`, in the
    /// written order. A find takes the whole specifier or a prefix up to a
    /// `/`, as Vite's alias plugin matches (`matches` in @rollup/plugin-alias).
    ///
    /// An entry skips a specifier that already is its replacement or lies
    /// under it, as oxc's alias does: the plugin host applies the alias
    /// before asking this resolver, so `{ process: "process/browser" }` would
    /// otherwise turn its `process/browser` into `process/browser/browser`
    /// (Vite's alias plugin resolves its rewrite with `skipSelf`).
    fn alias(&self, specifier: &str) -> Option<String> {
        self.aliases.iter().find_map(|entry| {
            let under = |base: &str| {
                specifier
                    .strip_prefix(base)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            if !entry.is_regex() && under(entry.replacement().trim_end_matches('/')) {
                return None;
            }
            entry.rewrite(specifier)
        })
    }

    /// `specifier` from `importer_dir`. A `resolve.alias` entry rewrites it
    /// first, as Vite's alias plugin runs ahead of tsconfig `paths`; the
    /// rewritten id then resolves with `paths` on, as the alias plugin hands
    /// it to the rest of the pipeline (`this.resolve(updatedId, …, { skipSelf })`).
    /// tsconfig `paths` apply as Vite's own resolver applies them
    /// ([`TsconfigPaths`]); vite-tsconfig-paths answers in the plugin host
    /// before an id reaches oj.
    pub fn resolve(&self, importer_dir: &Path, specifier: &str) -> Result<PathBuf, ResolveFailure> {
        self.resolve_at(importer_dir, None, specifier)
    }

    /// [`Self::resolve`] from the importing file, whose owning tsconfig
    /// gives the `paths` with `resolve.tsconfigPaths`, as in Vite.
    pub fn resolve_from(
        &self,
        importer: &Path,
        specifier: &str,
    ) -> Result<PathBuf, ResolveFailure> {
        let file = clean_importer(importer);
        let dir = file.parent().unwrap_or(&self.root);
        self.resolve_at(dir, Some(file), specifier)
    }

    /// `specifier` as Node resolution finds it: no `resolve.alias`, no
    /// tsconfig `paths` (Vite's `tryNodeResolve`, what its SSR
    /// externalization check uses).
    pub fn resolve_plain(
        &self,
        importer_dir: &Path,
        specifier: &str,
    ) -> Result<PathBuf, ResolveFailure> {
        self.resolve_with(&self.no_paths, importer_dir, specifier)
    }

    fn resolve_at(
        &self,
        importer_dir: &Path,
        importer: Option<&Path>,
        specifier: &str,
    ) -> Result<PathBuf, ResolveFailure> {
        let Some(aliased) = self.alias(specifier) else {
            return self.resolve_unaliased(importer_dir, importer, specifier);
        };
        self.resolve_unaliased(importer_dir, importer, &aliased)
            .map_err(|failure| ResolveFailure {
                specifier: specifier.to_string(),
                reason: format!("aliased to '{aliased}': {}", failure.reason),
                ..failure
            })
    }

    /// `specifier` past the alias step, with tsconfig `paths` as the app's
    /// Vite applies them ([`TsconfigPaths`]).
    fn resolve_unaliased(
        &self,
        importer_dir: &Path,
        importer: Option<&Path>,
        specifier: &str,
    ) -> Result<PathBuf, ResolveFailure> {
        // A root tsconfig that does not parse leaves the `paths` unknown:
        // oxc's resolver fails with an error that names it, not a guess.
        // Vite's own resolver meets it where it reads the file
        // (`resolve_native`); with no `paths` step the error would be
        // nobody's, so these modes keep it. Standing in for
        // vite-tsconfig-paths, oj drops the file as the plugin does (on
        // record for the dev server's line) and maps through the rest.
        if matches!(
            self.tsconfig_paths,
            TsconfigPaths::Plugin | TsconfigPaths::Neither
        ) && self.root_tsconfig_fails()
        {
            return self.resolve_with(&self.inner, importer_dir, specifier);
        }
        let plain = || self.resolve_with(&self.no_paths, importer_dir, specifier);
        let native = || self.resolve_native(importer_dir, importer, specifier);
        match self.tsconfig_paths {
            // vite-tsconfig-paths runs in the plugin host, ahead of oj's
            // resolver, with its own options: what it passed on reaches
            // vite:resolve, which applies no `paths` (or Vite's own resolver's,
            // with `resolve.tsconfigPaths` too).
            TsconfigPaths::Plugin | TsconfigPaths::Neither | TsconfigPaths::Off => plain(),
            // No host runs the plugin: oj maps as it maps, and what it
            // passes on reaches vite:resolve, which applies no `paths`.
            TsconfigPaths::PluginStandIn => self
                .plugin_mapping(importer_dir, importer, specifier)
                .map_or_else(plain, Ok),
            // No host, and Vite's own resolver takes what the plugin
            // passes on.
            TsconfigPaths::PluginStandInNative => self
                .plugin_mapping(importer_dir, importer, specifier)
                .map_or_else(native, Ok),
            TsconfigPaths::Native | TsconfigPaths::PluginNative => native(),
        }
    }

    /// Whether `root/tsconfig.json` is there and oxc cannot load it (not
    /// JSON, an `extends` it cannot find, a reference that does not parse).
    fn root_tsconfig_fails(&self) -> bool {
        self.inner.options().tsconfig.is_some()
            && self.inner.resolve_tsconfig(&self.root_tsconfig).is_err()
    }

    /// vite-tsconfig-paths' answer for `specifier` as oj stands in for it
    /// ([`TsconfigPaths::PluginStandIn`]): the file its mapping names for
    /// the importer, resolved as Vite resolves a path (the plugin's
    /// `this.resolve`), or None where the plugin passes the specifier on.
    /// With only a directory, None: the plugin answers nothing without an
    /// importer (`resolveId`'s `if (!importer) return`), and its filter
    /// judges the importer's extension, which a directory has not (a
    /// stylesheet's `url()` or a virtual module's import stays as written).
    fn plugin_mapping(
        &self,
        importer_dir: &Path,
        importer: Option<&Path>,
        specifier: &str,
    ) -> Option<PathBuf> {
        let file = importer?;
        let resolve = |candidate: &Path| {
            self.resolve_with(&self.no_paths, importer_dir, &candidate.to_string_lossy())
                .ok()
        };
        // A config's `extends` of a package resolves as `require` does.
        self.stand_in.map(&self.no_paths, file, specifier, &resolve)
    }

    /// Vite's own resolver with `resolve.tsconfigPaths`: oxc with the
    /// tsconfig that owns the importer (`resolve_file`), or the one Vite's
    /// `tsconfig` option names.
    fn resolve_native(
        &self,
        importer_dir: &Path,
        importer: Option<&Path>,
        specifier: &str,
    ) -> Result<PathBuf, ResolveFailure> {
        // Vite's own resolver reads the root tsconfig: one that does not
        // parse fails the import with the error that names it.
        if self.root_tsconfig_fails() {
            return self.resolve_with(&self.inner, importer_dir, specifier);
        }
        // Vite's resolver resolves from the file, Vite's `tsconfig` option
        // or not (`resolve_file`: the reference whose `include` holds it).
        if self.should_dedupe(specifier) {
            return self.resolve_with(&self.native, importer_dir, specifier);
        }
        // With only a directory, a TypeScript file in it stands in.
        let stand_in;
        let file = match importer {
            Some(file) => file,
            None => {
                stand_in = importer_dir.join("__oj_importer__.ts");
                &stand_in
            }
        };
        match self.native.resolve_file(file, specifier) {
            Ok(resolution) => {
                match directory_entry(&self.native, importer_dir, specifier, &resolution) {
                    DirectoryEntry::Resolved(entry) => Ok(entry),
                    DirectoryEntry::NotApplicable => Ok(resolved_path(resolution)),
                    DirectoryEntry::Unresolvable(_) => {
                        self.resolve_with(&self.native, importer_dir, specifier)
                    }
                }
            }
            Err(err) => Err(ResolveFailure {
                specifier: specifier.to_string(),
                importer: importer_dir.to_path_buf(),
                reason: err.to_string(),
                ignored: err.is_ignore(),
            }),
        }
    }

    /// What a bundler whose own resolver applies tsconfig `paths` natively
    /// (rolldown: the importer's nearest tsconfig, oxc's order, ahead of
    /// packages) should do instead, for the app's [`TsconfigPaths`]. It
    /// steps in only where that native mapping would answer and Vite would
    /// not take it: everything else stays the bundler's, with its own
    /// conditions and import kinds. `native_after` is whether the bundler,
    /// like `vite build`, lets its native `paths` take what Vite's resolve
    /// plugin leaves (a dev server never does). For a `require`, ask the
    /// [`Self::require_variant`].
    pub fn tsconfig_answer(
        &self,
        importer: &Path,
        specifier: &str,
        native_after: bool,
    ) -> TsconfigAnswer {
        let file = clean_importer(importer);
        let dir = file.parent().unwrap_or(&self.root);
        let id = specifier.split('?').next().unwrap_or(specifier);
        let bare = !(id.starts_with('.') || id.starts_with('/') || id.contains('\0'));
        // Natively mapped (`resolve.tsconfigPaths`): the bundler's own
        // resolver answers as Vite's. vite-tsconfig-paths answered upstream
        // (it runs in the plugin host, ahead of this), so what reaches here
        // it passed on, as with neither.
        if !bare
            || matches!(
                self.tsconfig_paths,
                TsconfigPaths::Native | TsconfigPaths::PluginNative | TsconfigPaths::Off
            )
        {
            return TsconfigAnswer::Bundler;
        }
        // oj standing in for vite-tsconfig-paths answers ahead of this, as
        // the plugin would in the host; with `resolve.tsconfigPaths` too,
        // the bundler's own resolver takes what it passes on.
        if matches!(
            self.tsconfig_paths,
            TsconfigPaths::PluginStandIn | TsconfigPaths::PluginStandInNative
        ) {
            // The query goes back on the file, as the plugin re-attaches it
            // (`resolvedId += query`): an asset import's `?raw` or `?url`
            // reaches the bundle's asset step.
            if let Some(mapped) = self.plugin_mapping(dir, Some(file), specifier) {
                return TsconfigAnswer::File(mapped);
            }
            if self.tsconfig_paths == TsconfigPaths::PluginStandInNative {
                return TsconfigAnswer::Bundler;
            }
        }
        let native_hit = || self.native_hit(file, dir, id);
        let plain = || self.resolve_with(&self.no_paths, dir, specifier).ok();
        let leftover = || {
            if native_after {
                TsconfigAnswer::Bundler
            } else {
                TsconfigAnswer::Unresolved
            }
        };
        if native_hit().is_none() {
            return TsconfigAnswer::Bundler;
        }
        plain().map_or_else(leftover, TsconfigAnswer::File)
    }

    /// The file the bundler's own resolver would map `id` to through
    /// tsconfig `paths` or `baseUrl`: the importer's nearest tsconfig
    /// (references followed), its targets in oxc's order.
    fn native_hit(&self, file: &Path, dir: &Path, id: &str) -> Option<PathBuf> {
        let tsconfig = self.tsconfigs.find_tsconfig(file).ok()??;
        tsconfig
            .resolve_path_alias_or_base_url(id)
            .iter()
            .find_map(|c| {
                self.resolve_with(&self.no_paths, dir, &c.to_string_lossy())
                    .ok()
            })
    }

    /// An `import.meta.glob` pattern through tsconfig `paths`, as Vite's
    /// resolve plugin maps one with `resolve.tsconfigPaths` (after the
    /// aliases): the `paths` or `baseUrl` of the tsconfig that owns
    /// `importer` (or the one Vite's `tsconfig` option names), unchecked on
    /// disk, the first target (`resolve_tsconfig_path_alias`). Else none:
    /// vite-tsconfig-paths has no answer for a glob, which names no file.
    pub fn glob_mapped(&self, importer: &Path, pattern: &str) -> Option<String> {
        if !matches!(
            self.tsconfig_paths,
            TsconfigPaths::Native
                | TsconfigPaths::PluginNative
                | TsconfigPaths::PluginStandInNative
        ) {
            return None;
        }
        let importer = clean_importer(importer);
        let tsconfig = self.native.find_tsconfig(importer).ok()??;
        let first = tsconfig
            .resolve_path_alias_or_base_url(pattern)
            .into_iter()
            .next()?;
        Some(first.to_string_lossy().into_owned())
    }

    fn resolve_with(
        &self,
        resolver: &Resolver,
        importer_dir: &Path,
        specifier: &str,
    ) -> Result<PathBuf, ResolveFailure> {
        let deduped = self.should_dedupe(specifier);
        let base = if deduped {
            self.root.as_path()
        } else {
            importer_dir
        };
        let failure = |reason: String, ignored: bool| ResolveFailure {
            specifier: specifier.to_string(),
            importer: importer_dir.to_path_buf(),
            reason,
            ignored,
        };
        match resolver.resolve(base, specifier) {
            Ok(resolution) => {
                match directory_entry(resolver, base, specifier, &resolution) {
                    DirectoryEntry::Resolved(entry) => Ok(entry),
                    DirectoryEntry::NotApplicable => Ok(resolved_path(resolution)),
                    DirectoryEntry::Unresolvable(dir) => Err(failure(
                        format!(
                            "failed to resolve entry for package '{}': its exports name a missing file and no index exists",
                            dir.display()
                        ),
                        false,
                    )),
                }
            }
            Err(err) => {
                // A deduped package installed only nested: retry from the importer.
                if deduped {
                    if let Ok(resolution) = resolver.resolve(importer_dir, specifier) {
                        return Ok(resolved_path(resolution));
                    }
                }
                Err(failure(err.to_string(), err.is_ignore()))
            }
        }
    }
}

/// The resolved path with its query and fragment, which is the path itself
/// when there are none (the common case takes it over instead of copying).
fn resolved_path(resolution: oxc_resolver::Resolution) -> PathBuf {
    if resolution.query().is_none() && resolution.fragment().is_none() {
        resolution.into_path_buf()
    } else {
        resolution.full_path()
    }
}

/// Whether `specifier` is a bare import of a `resolve.dedupe` package, which
/// resolves from the root so nested copies collapse to one instance (rolldown's
/// vite resolve plugin, should_dedupe: the package name read with any query on).
pub fn dedupes<'a>(dedupe: impl IntoIterator<Item = &'a String>, specifier: &str) -> bool {
    if specifier.starts_with('.') || specifier.starts_with('/') {
        return false;
    }
    let name = package_name(specifier);
    dedupe.into_iter().any(|d| d == name)
}

/// An importer id as a file path: its query and hash dropped.
fn clean_importer(importer: &Path) -> &Path {
    Path::new(
        importer
            .to_str()
            .and_then(|p| p.split(['?', '#']).next())
            .unwrap_or_default(),
    )
}

/// [`OjResolver::tsconfig_answer`]'s verdict for a bundler.
#[derive(Debug, PartialEq, Eq)]
pub enum TsconfigAnswer {
    /// Resolve to this file.
    File(PathBuf),
    /// Leave the id to the bundler's own resolver.
    Bundler,
    /// Nothing answers the id, as in Vite.
    Unresolved,
}

/// Vite's searchForWorkspaceRoot: the first workspace marker walking up
/// (`pnpm-workspace.yaml`, `lerna.json`, a `package.json` with `workspaces`,
/// a `deno.json(c)` with `workspace`), else the nearest ancestor with a
/// `package.json`, else `root`. `.git` is no marker.
pub fn workspace_root(root: &Path) -> PathBuf {
    // Found once per root: each resolver a server or a build constructs asks.
    static FOUND: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
    > = std::sync::LazyLock::new(Default::default);
    if let Some(found) = FOUND.lock().unwrap_or_else(|e| e.into_inner()).get(root) {
        return found.clone();
    }
    let found = search_workspace_root(root);
    FOUND
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(root.to_path_buf(), found.clone());
    found
}

/// [`workspace_root`] searched again, without the per-root memo.
pub fn search_workspace_root(root: &Path) -> PathBuf {
    let mut pkg_root: Option<PathBuf> = None;
    let mut dir = root;
    loop {
        if dir.join("pnpm-workspace.yaml").exists() || dir.join("lerna.json").exists() {
            return dir.to_path_buf();
        }
        if dir.join("package.json").exists() {
            if json_field_truthy(&dir.join("package.json"), "workspaces") {
                return dir.to_path_buf();
            }
            if pkg_root.is_none() {
                pkg_root = Some(dir.to_path_buf());
            }
        }
        if json_field_truthy(&dir.join("deno.json"), "workspace")
            || json_field_truthy(&dir.join("deno.jsonc"), "workspace")
        {
            return dir.to_path_buf();
        }
        match dir.parent() {
            Some(p) => dir = p,
            None => return pkg_root.unwrap_or_else(|| root.to_path_buf()),
        }
    }
}

/// The parsed `field` of a JSON file, truthy by JavaScript's rules.
fn json_field_truthy(file: &Path, field: &str) -> bool {
    let Ok(txt) = std::fs::read_to_string(file) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
        return false;
    };
    match v.get(field) {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `OjResolver::new` with `resolve.tsconfigPaths`: Vite's own resolver,
    /// what these tests check the `paths` against.
    fn native_with_options(
        root: &Path,
        conditions: &[String],
        alias: &[(String, String)],
        dedupe: &[String],
    ) -> OjResolver {
        OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: conditions.to_vec(),
                alias: alias.to_vec(),
                dedupe: dedupe.to_vec(),
                tsconfig_paths: TsconfigPaths::Native,
                ..ResolveSettings::default()
            },
        )
    }

    fn native_resolver(root: &Path) -> OjResolver {
        OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: ["browser", "import", "module", "development", "default"]
                    .map(String::from)
                    .to_vec(),
                tsconfig_paths: TsconfigPaths::Native,
                ..ResolveSettings::default()
            },
        )
    }

    fn playground_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../playground")
    }
    fn playground_src() -> PathBuf {
        playground_root().join("src")
    }

    #[test]
    fn resolves_relative_import_with_tsx_extension_probing() {
        let resolver = native_resolver(&playground_root());
        let resolved = resolver.resolve(&playground_src(), "./App").unwrap();
        assert!(resolved.ends_with("App.tsx"), "got {resolved:?}");
    }

    /// A project whose tsconfig `paths` name a declaration file for the
    /// client module, and `@/*` for the rest.
    fn supabase_project() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (file, body) in [
            (
                "src/integrations/supabase/client.ts",
                "export const who = 1;",
            ),
            ("src/appBackend.ts", "export const who = 2;"),
            (
                "src/types/existingSupabaseClient.d.ts",
                "export declare const supabase: 1;",
            ),
            ("src/lib/helper.ts", "export const helper = 1;"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/integrations/supabase/client": ["./src/types/existingSupabaseClient.d.ts"], "@/*": ["./src/*"] } } }"#,
            ),
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        tmp
    }

    fn aliased(root: &Path, alias: &[(&str, &str)]) -> OjResolver {
        let alias: Vec<(String, String)> = alias
            .iter()
            .map(|(f, r)| (f.to_string(), root.join(r).to_string_lossy().into_owned()))
            .collect();
        OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: vec!["import".to_string()],
                alias,
                tsconfig_paths: TsconfigPaths::Native,
                ..ResolveSettings::default()
            },
        )
    }

    // Vite's alias plugin runs ahead of tsconfig `paths`, and takes the first
    // entry that matches in the written order.
    #[test]
    fn an_alias_goes_before_tsconfig_paths_in_written_order() {
        let tmp = supabase_project();
        let root = tmp.path().canonicalize().unwrap();
        let src = root.join("src");
        let client = "@/integrations/supabase/client";
        let specific_first = aliased(
            &root,
            &[
                ("@/integrations/supabase/client", "src/appBackend.ts"),
                ("@", "src"),
            ],
        );
        assert_eq!(
            specific_first.resolve(&src, client).unwrap(),
            src.join("appBackend.ts")
        );
        let at_first = aliased(
            &root,
            &[
                ("@", "src"),
                ("@/integrations/supabase/client", "src/appBackend.ts"),
            ],
        );
        assert_eq!(
            at_first.resolve(&src, client).unwrap(),
            src.join("integrations/supabase/client.ts")
        );
        // A find takes the whole specifier or a prefix up to a `/`, nothing
        // else; `$` is no anchor (@rollup/plugin-alias has no such rule).
        let prefix = aliased(&root, &[("@/li", "src/appBackend.ts")]);
        assert_eq!(
            prefix.resolve(&src, "@/lib/helper").unwrap(),
            src.join("lib/helper.ts"),
            "the paths answer what no find takes"
        );
        let dollar = aliased(&root, &[("@/lib$", "src/appBackend.ts")]);
        assert_eq!(
            dollar.resolve(&src, "@/lib/helper").unwrap(),
            src.join("lib/helper.ts")
        );
    }

    // The alias plugin hands the rewritten id to the rest of the pipeline,
    // where tsconfig `paths` still map it: an alias to a `paths` name works.
    #[test]
    fn an_aliased_id_still_goes_through_tsconfig_paths() {
        let tmp = supabase_project();
        let root = tmp.path().canonicalize().unwrap();
        let src = root.join("src");
        let resolver = native_with_options(
            &root,
            &["import".to_string()],
            &[("~lib".to_string(), "@/lib".to_string())],
            &[],
        );
        assert_eq!(
            resolver.resolve(&src, "~lib/helper").unwrap(),
            src.join("lib/helper.ts")
        );
        // The rewritten id is not aliased again (`skipSelf`).
        let looped = native_with_options(
            &root,
            &["import".to_string()],
            &[
                ("~a".to_string(), "~b/helper".to_string()),
                (
                    "~b".to_string(),
                    root.join("src/lib").to_string_lossy().into_owned(),
                ),
            ],
            &[],
        );
        let failure = looped.resolve(&src, "~a").unwrap_err();
        assert_eq!(failure.specifier, "~a");
        assert!(
            failure.reason.contains("aliased to '~b/helper'"),
            "{failure}"
        );
    }

    // The plugin host applies the alias, then asks this resolver for the
    // rewritten id: an entry whose replacement lies under its own find must
    // not apply again (oxc's alias guard; Vite resolves with `skipSelf`).
    #[test]
    fn an_alias_skips_an_id_already_under_its_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let pkg = root.join("node_modules/process");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"process","main":"index.js"}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("index.js"), "").unwrap();
        std::fs::write(pkg.join("browser.js"), "").unwrap();
        let resolver = native_with_options(
            &root,
            &["import".to_string()],
            &[("process".to_string(), "process/browser".to_string())],
            &[],
        );
        assert_eq!(
            resolver.resolve(&root, "process").unwrap(),
            pkg.join("browser.js")
        );
        assert_eq!(
            resolver.resolve(&root, "process/browser").unwrap(),
            pkg.join("browser.js"),
            "the rewritten id resolves as is"
        );
    }

    /// A project tree from `(file, body)` pairs.
    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for (file, body) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        (tmp, root)
    }

    fn moded(root: &Path, mode: TsconfigPaths, alias: &[(String, String)]) -> OjResolver {
        OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: vec!["import".to_string()],
                alias: alias.to_vec(),
                tsconfig_paths: mode,
                ..ResolveSettings::default()
            },
        )
    }

    const EXACT_AND_STAR: &[(&str, &str)] = &[
        (
            "tsconfig.json",
            r#"{ "compilerOptions": { "paths": { "@/x": ["./src/a.ts"], "@/client": ["./src/client.d.ts"], "@/*": ["./src/*"], "events": ["./src/events.ts"] } } }"#,
        ),
        ("src/a.ts", ""),
        ("src/x.ts", ""),
        ("src/client.d.ts", ""),
        ("src/client.ts", ""),
        ("src/events.ts", ""),
        (
            "node_modules/events/package.json",
            r#"{"name":"events","main":"events.js"}"#,
        ),
        ("node_modules/events/events.js", ""),
    ];

    // How the app's Vite applies tsconfig `paths`: vite-tsconfig-paths in the
    // host (none left for oj), Vite 8's own (`resolve.tsconfigPaths`: the
    // exact key first, a declaration file served), or none in dev.
    #[test]
    fn tsconfig_paths_follow_how_the_app_turns_them_on() {
        let (_tmp, root) = tree(EXACT_AND_STAR);
        let src = root.join("src");
        // vite-tsconfig-paths answers in the plugin host, ahead of this: what
        // reaches oj it passed on, and vite:resolve applies no `paths`.
        let plugin = moded(&root, TsconfigPaths::Plugin, &[]);
        assert!(plugin.resolve(&src, "@/x").is_err());
        assert_eq!(
            plugin.resolve(&src, "events").unwrap(),
            root.join("node_modules/events/events.js")
        );

        let native = moded(&root, TsconfigPaths::Native, &[]);
        assert_eq!(native.resolve(&src, "@/x").unwrap(), src.join("a.ts"));
        assert_eq!(
            native.resolve(&src, "@/client").unwrap(),
            src.join("client.d.ts")
        );

        let neither = moded(&root, TsconfigPaths::Neither, &[]);
        assert_eq!(
            neither.resolve(&src, "events").unwrap(),
            root.join("node_modules/events/events.js"),
        );
        assert!(
            neither.resolve(&src, "@/x").is_err(),
            "Vite's dev server applies no paths"
        );

        let off = moded(&root, TsconfigPaths::Off, &[]);
        assert!(off.resolve(&src, "@/x").is_err());
    }

    // A bundler whose own resolver applies `paths` natively (oxc's order,
    // ahead of packages) takes the plain answer first with neither, or with
    // vite-tsconfig-paths (which answered upstream, in the plugin host), and
    // keeps its own with `resolve.tsconfigPaths`.
    #[test]
    fn a_bundler_takes_the_answer_the_mode_gives() {
        let (_tmp, root) = tree(EXACT_AND_STAR);
        let m = root.join("src/m.ts");
        let plugin = moded(&root, TsconfigPaths::Plugin, &[]);
        use TsconfigAnswer::*;
        assert_eq!(plugin.tsconfig_answer(&m, "@/x", false), Unresolved);
        assert_eq!(
            plugin.tsconfig_answer(&m, "events", false),
            File(root.join("node_modules/events/events.js"))
        );
        let fallback = moded(&root, TsconfigPaths::Neither, &[]);
        assert_eq!(
            fallback.tsconfig_answer(&m, "events", false),
            File(root.join("node_modules/events/events.js"))
        );
        assert_eq!(
            fallback.tsconfig_answer(&m, "@/x", false),
            Unresolved,
            "Vite's dev server applies no paths"
        );
        assert_eq!(
            fallback.tsconfig_answer(&m, "react", false),
            Bundler,
            "no pattern: the bundler's"
        );
        let native = moded(&root, TsconfigPaths::Native, &[]);
        assert_eq!(native.tsconfig_answer(&m, "@/x", false), Bundler);
        let both = moded(&root, TsconfigPaths::PluginNative, &[]);
        assert_eq!(both.tsconfig_answer(&m, "@/x", false), Bundler);
    }

    // Vite's own resolver (`resolve.tsconfigPaths`) uses the tsconfig that
    // owns the importer: Vite's template root with no files hands `src` to
    // the app project; a file no project includes gets no `paths`; a nested
    // package's own tsconfig maps its imports. Vite's `tsconfig` option
    // names the one file instead.
    #[test]
    fn native_paths_come_from_the_tsconfig_that_owns_the_importer() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./tsconfig.node.json" }, { "path": "./tsconfig.app.json" }] }"#,
            ),
            ("tsconfig.node.json", r#"{ "include": ["vite.config.ts"] }"#),
            (
                "tsconfig.app.json",
                r#"{ "include": ["src"], "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            ("other/m.ts", ""),
            (
                "pkg/tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "~/*": ["./lib/*"] } } }"#,
            ),
            ("pkg/lib/b.ts", ""),
            ("pkg/m.ts", ""),
        ]);
        let native = moded(&root, TsconfigPaths::Native, &[]);
        assert_eq!(
            native.resolve_from(&root.join("src/m.ts"), "@/a").unwrap(),
            root.join("src/a.ts")
        );
        assert!(native
            .resolve_from(&root.join("other/m.ts"), "@/a")
            .is_err());
        assert_eq!(
            native.resolve_from(&root.join("pkg/m.ts"), "~/b").unwrap(),
            root.join("pkg/lib/b.ts")
        );
        let named = OjResolver::with_settings(
            &root,
            ResolveSettings {
                conditions: vec!["import".to_string()],
                tsconfig_paths: TsconfigPaths::Native,
                tsconfig_file: Some(root.join("tsconfig.app.json")),
                ..ResolveSettings::default()
            },
        );
        assert_eq!(
            named.resolve_from(&root.join("pkg/m.ts"), "@/a").unwrap(),
            root.join("src/a.ts")
        );
        // A glob maps through the importer's own tsconfig, its first target.
        assert_eq!(
            native.glob_mapped(&root.join("src/m.ts"), "@/pages/*.ts"),
            Some(root.join("src/pages/*.ts").to_string_lossy().into_owned())
        );
        assert_eq!(
            native.glob_mapped(&root.join("pkg/m.ts"), "~/views/*.ts"),
            Some(
                root.join("pkg/lib/views/*.ts")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(
            native.glob_mapped(&root.join("pkg/m.ts"), "@/pages/*.ts"),
            None
        );
        assert_eq!(
            named.glob_mapped(&root.join("pkg/m.ts"), "@/pages/*.ts"),
            Some(root.join("src/pages/*.ts").to_string_lossy().into_owned()),
            "Vite's `tsconfig` option names the one file"
        );
    }

    // A bundler that lets its native `paths` take Vite's leftovers (a build)
    // gets `Bundler` where a dev server's gets `Unresolved`; a `paths` key
    // named like a package leaves the package in every mode but Native.
    #[test]
    fn a_build_bundler_keeps_its_native_paths_for_leftovers() {
        let (_tmp, root) = tree(EXACT_AND_STAR);
        let m = root.join("src/m.ts");
        let fallback = moded(&root, TsconfigPaths::Neither, &[]);
        assert_eq!(
            fallback.tsconfig_answer(&m, "events", true),
            TsconfigAnswer::File(root.join("node_modules/events/events.js"))
        );
        assert_eq!(
            fallback.tsconfig_answer(&root.join("src/m.js"), "@/nothing", true),
            TsconfigAnswer::Bundler
        );
        assert_eq!(
            fallback.tsconfig_answer(&root.join("src/m.js"), "@/nothing", false),
            TsconfigAnswer::Bundler
        );
        assert_eq!(
            fallback.tsconfig_answer(&m, "@/x", true),
            TsconfigAnswer::Bundler,
            "what plain resolution leaves goes to the build's native order"
        );
    }

    // With `baseUrl` (the shadcn template's `"."`), a package import and a
    // Node builtin stay the bundler's: only an id the native mapping or the
    // plugin actually resolves is taken, so the bundler keeps its own
    // conditions and import kinds.
    #[test]
    fn a_base_url_leaves_packages_and_builtins_to_the_bundler() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            (
                "node_modules/clsx/package.json",
                r#"{"name":"clsx","exports":{".":{"import":"./clsx.mjs","default":"./clsx.js"}}}"#,
            ),
            ("node_modules/clsx/clsx.mjs", ""),
            ("node_modules/clsx/clsx.js", ""),
        ]);
        let m = root.join("src/m.ts");
        for mode in [TsconfigPaths::Plugin, TsconfigPaths::Neither] {
            let resolver = moded(&root, mode, &[]);
            for native_after in [false, true] {
                assert_eq!(
                    resolver.tsconfig_answer(&m, "clsx", native_after),
                    TsconfigAnswer::Bundler,
                    "{mode:?}"
                );
                assert_eq!(
                    resolver.tsconfig_answer(&m, "path", native_after),
                    TsconfigAnswer::Bundler,
                    "{mode:?}"
                );
            }
        }
    }

    // Vite's resolver resolves from the importing file with Vite's `tsconfig`
    // option too: the reference whose `include` holds it maps it.
    #[test]
    fn the_tsconfig_option_still_picks_the_reference_that_owns_the_importer() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./tsconfig.node.json" }, { "path": "./tsconfig.app.json" }] }"#,
            ),
            ("tsconfig.node.json", r#"{ "include": ["vite.config.ts"] }"#),
            (
                "tsconfig.app.json",
                r#"{ "include": ["src"], "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
        ]);
        let resolver = OjResolver::with_settings(
            &root,
            ResolveSettings {
                conditions: vec!["import".to_string()],
                tsconfig_paths: TsconfigPaths::Native,
                tsconfig_file: Some(root.join("tsconfig.json")),
                ..ResolveSettings::default()
            },
        );
        assert_eq!(
            resolver
                .resolve_from(&root.join("src/m.ts"), "@/a")
                .unwrap(),
            root.join("src/a.ts")
        );
    }

    #[test]
    fn resolves_tsconfig_paths_alias() {
        let resolver = native_resolver(&playground_root());
        let resolved = resolver.resolve(&playground_src(), "@/App").unwrap();
        assert!(resolved.ends_with("App.tsx"), "alias @/App -> {resolved:?}");
    }

    #[test]
    fn resolves_config_alias() {
        let resolver = OjResolver::with_options(
            &playground_root(),
            &["browser", "import", "default"].map(String::from),
            &[("~".to_string(), "./src".to_string())],
            &[],
        );
        let resolved = resolver.resolve(&playground_root(), "~/App").unwrap();
        assert!(resolved.ends_with("App.tsx"), "alias ~/App -> {resolved:?}");
    }

    #[test]
    fn dedupe_collapses_nested_copy_to_root() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/dedupe");
        let nested_dir = root.join("pkg");
        let conds = ["import", "default"].map(String::from);
        // Without dedupe: the importer's nested copy wins.
        let plain = OjResolver::with_options(&root, &conds, &[], &[]);
        let n = plain.resolve(&nested_dir, "dep").unwrap();
        assert!(
            n.to_string_lossy().contains("pkg/node_modules/dep"),
            "without dedupe expected nested copy, got {n:?}",
        );
        // With dedupe: collapses to the root copy.
        let deduped = OjResolver::with_options(&root, &conds, &[], &["dep".to_string()]);
        let r = deduped.resolve(&nested_dir, "dep").unwrap();
        assert!(
            !r.to_string_lossy().contains("pkg/node_modules/dep")
                && r.to_string_lossy().contains("dedupe/node_modules/dep"),
            "with dedupe expected the root copy, got {r:?}",
        );
        // Subpaths of a deduped package dedupe too.
        let deduped2 = OjResolver::with_options(&root, &conds, &[], &["dep".to_string()]);
        assert!(deduped2.resolve(&nested_dir, "dep").is_ok());
    }

    #[test]
    fn remaps_ts_output_extensions_for_every_fs_path() {
        // Vite's tryCleanFsResolve: a `.js`/`.jsx`/`.mjs`/`.cjs` import with no
        // file on disk resolves to its TS source, for relative, aliased and
        // tsconfig-paths imports alike; an existing `.js` still wins over `.ts`.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/tsout");
        let src = root.join("src/lib");
        let r = native_with_options(
            &root,
            &["import", "default"].map(String::from),
            &[("~".to_string(), "./src".to_string())],
            &[],
        );
        let ends = |spec: &str, suffix: &str| {
            let p = r
                .resolve(&src, spec)
                .unwrap_or_else(|e| panic!("{spec}: {e}"));
            assert!(p.ends_with(suffix), "{spec} -> {p:?}, want *{suffix}");
        };
        ends("../utils/a.js", "utils/a.ts");
        ends("@/utils/a.js", "utils/a.ts");
        ends("~/utils/a.js", "utils/a.ts");
        ends("@/utils/comp.js", "utils/comp.tsx");
        ends("@/utils/j.jsx", "utils/j.tsx");
        ends("@/utils/m.mjs", "utils/m.mts");
        ends("@/utils/c.cjs", "utils/c.cts");
        ends("@/utils/both.js", "utils/both.js");
        ends("@/utils/a", "utils/a.ts");
        assert!(r.resolve(&src, "@/utils/missing.js").is_err());
    }

    #[test]
    fn reports_unresolvable_specifier() {
        let resolver = native_resolver(&playground_root());
        let err = resolver
            .resolve(&playground_src(), "./does-not-exist")
            .unwrap_err();
        assert_eq!(err.specifier, "./does-not-exist");
    }

    #[test]
    fn resolves_exports_per_condition() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/dual");
        let browser =
            OjResolver::with_conditions(&dir, &["browser", "import", "default"].map(String::from));
        let node =
            OjResolver::with_conditions(&dir, &["node", "import", "default"].map(String::from));
        assert!(browser
            .resolve(&dir, "dual-pkg")
            .unwrap()
            .ends_with("browser.js"));
        assert!(node.resolve(&dir, "dual-pkg").unwrap().ends_with("node.js"));
    }

    #[test]
    fn require_variant_swaps_the_import_condition_for_require() {
        // Vite getConditions: a require() resolves with `require`, not `import`,
        // so a dual package's exports map picks its CJS build for a requirer.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/dual");
        let importer = OjResolver::with_conditions(
            &dir,
            &["browser", "import", "development", "default"].map(String::from),
        );
        let requirer = importer.require_variant();
        assert!(importer
            .resolve(&dir, "esm-cjs")
            .unwrap()
            .ends_with("esm.mjs"));
        assert!(requirer
            .resolve(&dir, "esm-cjs")
            .unwrap()
            .ends_with("cjs.cjs"));
        // Conditions other than import are untouched (browser still wins).
        assert!(requirer
            .resolve(&dir, "dual-pkg")
            .unwrap()
            .ends_with("browser.js"));
    }

    #[test]
    fn default_condition_resolves_the_fallback_export() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/dual");
        let resolver = OjResolver::with_conditions(&dir, &["default".to_string()]);
        assert!(resolver
            .resolve(&dir, "dual-pkg")
            .unwrap()
            .ends_with("default.js"));
    }

    #[test]
    fn server_resolver_ignores_the_browser_field_like_vite_ssr() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/mainfields");
        let server = OjResolver::with_settings(
            &dir,
            ResolveSettings {
                conditions: ["node", "import", "default"].map(String::from).to_vec(),
                server: true,
                ..ResolveSettings::default()
            },
        );
        // DEFAULT_SERVER_MAIN_FIELDS has no `browser`, so the `browser` object
        // remap (./node.js -> ./browser.js) does not apply on the server.
        assert!(
            server.resolve(&dir, "br-pkg").unwrap().ends_with("node.js"),
            "ssr keeps the node build: {:?}",
            server.resolve(&dir, "br-pkg")
        );
        assert!(
            server.resolve(&dir, "mf-pkg").unwrap().ends_with("esm.js"),
            "module still leads"
        );
        // Naming `browser` in a server mainFields opts back in (Vite: mapping
        // applies whenever the effective mainFields include it).
        let opted_in = OjResolver::with_settings(
            &dir,
            ResolveSettings {
                conditions: ["node", "import", "default"].map(String::from).to_vec(),
                main_fields: Some(["browser", "module", "main"].map(String::from).to_vec()),
                server: true,
                ..ResolveSettings::default()
            },
        );
        assert!(opted_in
            .resolve(&dir, "br-pkg")
            .unwrap()
            .ends_with("browser.js"));
        assert_eq!(
            default_server_main_fields(),
            ["module", "jsnext:main", "jsnext", "main"].map(String::from)
        );
    }

    #[test]
    fn prefers_module_field_and_browser_object_remap() {
        // Vite default mainFields: an ESM-only package (module field, no exports)
        // must resolve to its module entry, not fall back to CJS main; and the
        // package.json `browser` object must remap the resolved file.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/mainfields");
        let r = native_resolver(&dir);
        assert!(
            r.resolve(&dir, "mf-pkg").unwrap().ends_with("esm.js"),
            "module field must win over main: {:?}",
            r.resolve(&dir, "mf-pkg")
        );
        assert!(
            r.resolve(&dir, "br-pkg").unwrap().ends_with("browser.js"),
            "browser object must remap main: {:?}",
            r.resolve(&dir, "br-pkg")
        );
    }

    #[test]
    fn resolves_package_subpath_exports_and_enforces_encapsulation() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/subpath");
        let resolver = native_resolver(&dir);
        assert!(resolver
            .resolve(&dir, "sub-pkg")
            .unwrap()
            .ends_with("index.js"));
        assert!(resolver
            .resolve(&dir, "sub-pkg/feature")
            .unwrap()
            .ends_with("feature.js"));
        assert!(
            resolver.resolve(&dir, "sub-pkg/internal").is_err(),
            "unlisted subpath must not resolve"
        );
    }

    #[test]
    fn resolves_json_css_and_explicit_extensions() {
        let resolver = native_resolver(&playground_root());
        let src = playground_src();
        assert!(resolver
            .resolve(&src, "./data.json")
            .unwrap()
            .ends_with("data.json"));
        assert!(resolver
            .resolve(&src, "./App.tsx")
            .unwrap()
            .ends_with("App.tsx"));
        assert!(
            resolver
                .resolve(&src, "./Counter.module.css")
                .unwrap()
                .ends_with("Counter.module.css"),
            "exact-path .css should resolve",
        );
    }

    #[test]
    fn default_extensions_probe_in_vite_order() {
        // Vite's DEFAULT_EXTENSIONS: .js before .ts, and .mts is probed.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("both.js"), "export const js = 1;").unwrap();
        std::fs::write(root.join("both.ts"), "export const ts = 1;").unwrap();
        std::fs::write(root.join("modern.mts"), "export const m = 1;").unwrap();
        std::fs::write(root.join("main.ts"), "").unwrap();
        let resolver = native_resolver(root);
        assert!(
            resolver
                .resolve(root, "./both")
                .unwrap()
                .ends_with("both.js"),
            ".js wins over a sibling .ts as in Vite",
        );
        assert!(
            resolver
                .resolve(root, "./modern")
                .unwrap()
                .ends_with("modern.mts"),
            ".mts is in the default probe list",
        );
        assert_eq!(
            default_extensions(),
            [".mjs", ".js", ".mts", ".ts", ".jsx", ".tsx", ".json"].map(String::from)
        );
    }

    #[test]
    fn dep_relative_extensionless_prefers_js_over_stray_ts() {
        // The Start host finishes a dependency's extensionless relative import
        // through this resolver (crates/oj/src/start_host.rs, node_modules
        // branch): a published .js build must outrank a stray .ts source
        // shipped next to it, per the default extension order.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./greet").unwrap();
        assert!(
            hit.ends_with("greet.js"),
            "expected the .js build, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_resolves_nested_package_entry() {
        // Same seam: a relative directory import inside a dependency whose
        // subdir carries its own package.json (no index.*) resolves through
        // that manifest, module over main — Vite's tryCleanFsResolve consults
        // the directory package before probing index files.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./helpers").unwrap();
        assert!(
            hit.ends_with("helpers/m.js"),
            "expected the module entry, got {hit:?}"
        );
    }

    #[test]
    fn app_relative_directory_reads_exports_off_the_manifest_oxc_found() {
        // Outside node_modules the resolution carries the nearest manifest:
        // the directory's own when it has one (its exports decide the
        // entry), the app's when it has none (the index stands, nothing
        // read), or none at all.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(src.join("widget")).unwrap();
        std::fs::create_dir_all(src.join("plain")).unwrap();
        std::fs::write(root.join("package.json"), r#"{"name":"app"}"#).unwrap();
        std::fs::write(
            src.join("widget/package.json"),
            r#"{"exports":{".":{"import":"./w.mjs","default":"./w.js"}},"main":"./main.js"}"#,
        )
        .unwrap();
        for file in [
            "widget/w.mjs",
            "widget/w.js",
            "widget/main.js",
            "widget/index.js",
        ] {
            std::fs::write(src.join(file), "export {};").unwrap();
        }
        std::fs::write(src.join("plain/index.js"), "export {};").unwrap();
        for resolver in [OjResolver::new(&root), native_resolver(&root)] {
            assert_eq!(
                resolver.resolve(&src, "./widget").unwrap(),
                src.join("widget/w.mjs")
            );
            assert_eq!(
                resolver.resolve(&src, "./plain").unwrap(),
                src.join("plain/index.js")
            );
            assert_eq!(
                resolver.resolve(&src, "./plain/index").unwrap(),
                src.join("plain/index.js")
            );
        }
        std::fs::remove_file(root.join("package.json")).unwrap();
        let resolver = OjResolver::new(&root);
        assert_eq!(
            resolver.resolve(&src, "./widget").unwrap(),
            src.join("widget/w.mjs")
        );
        assert_eq!(
            resolver.resolve(&src, "./plain").unwrap(),
            src.join("plain/index.js")
        );
    }

    #[test]
    fn dep_relative_directory_exports_map_beats_main_fields() {
        // Vite's resolvePackageEntry consults `exports["."]` before the
        // mainFields walk even for a path-reached directory, where Node binds
        // `exports` only at the package-name boundary; directory_exports_entry
        // carries the Vite rule over the inner resolver's Node behavior.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./exports-dir").unwrap();
        assert!(
            hit.ends_with("exports-dir/e.js"),
            "expected the exports entry, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_without_entry_fields_falls_back_to_index() {
        // Vite's resolvePackageEntry defaults to index.js/json/node when the
        // manifest names no entry; Node rejects the directory import outright.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./bare-dir").unwrap();
        assert!(
            hit.ends_with("bare-dir/index.js"),
            "expected index fallback, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_exports_under_server_settings() {
        // Same exports-beats-mainFields contract, but through the exact
        // settings shape the SSR server builds (server list, symlinks
        // followed), so a server-only regression cannot hide behind the
        // default-constructor test above.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = OjResolver::with_settings(
            &root,
            ResolveSettings {
                conditions: ["module", "node", "development", "import", "default"]
                    .map(String::from)
                    .to_vec(),
                server: true,
                ..ResolveSettings::default()
            },
        );
        let hit = resolver.resolve(&dir, "./exports-dir").unwrap();
        assert!(
            hit.ends_with("exports-dir/e.js"),
            "expected the exports entry, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_broken_exports_falls_to_index_not_main_fields() {
        // Vite: once exports names an entry, mainFields never run — a target
        // missing on disk throws in resolvePackageEntry and tryCleanFsResolve
        // falls to index probing.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./broken-exports-idx").unwrap();
        assert!(
            hit.ends_with("broken-exports-idx/index.js"),
            "expected the index fallback, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_broken_exports_without_index_fails() {
        // ... and with no index either, the resolution fails as under Vite,
        // instead of quietly using the module/main pick exports superseded.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let err = resolver
            .resolve(&dir, "./broken-exports-noidx")
            .unwrap_err();
        assert!(
            err.reason.contains("exports name a missing file"),
            "expected the package-entry failure, got {err:?}"
        );
    }

    #[test]
    fn dep_relative_directory_exports_only_manifest_resolves() {
        // A manifest with exports and neither entry fields nor an index fails
        // the inner resolver's Node algorithm outright; Vite still enters it
        // through exports["."].
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./exports-only").unwrap();
        assert!(
            hit.ends_with("exports-only/e.js"),
            "expected the exports entry, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_exports_string_sugar() {
        // Node's exports sugar: a bare string is the "." target
        // ("exports": "./s.js"), the commonest shape in small packages; it
        // outranks the module field like any exports entry.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./sugar-string").unwrap();
        assert!(
            hit.ends_with("sugar-string/s.js"),
            "expected the string-sugar entry, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_exports_conditions_sugar() {
        // The other sugar: a top-level conditions object with no "." key is
        // itself the "." target; source order picks "import" before "default".
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./sugar-conditions").unwrap();
        assert!(
            hit.ends_with("sugar-conditions/i.js"),
            "expected the import-condition entry, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_exports_without_matching_condition_falls_to_index() {
        // resolve.exports THROWS on a truthy exports field with no derivable
        // "." target ('No known conditions'), and resolvePackageEntry turns
        // any throw into packageEntryFailure — mainFields never run, index
        // probing does. "require" is absent from the import-side conditions.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./nomatch-idx").unwrap();
        assert!(
            hit.ends_with("nomatch-idx/index.js"),
            "expected the index fallback, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_exports_without_matching_condition_or_index_fails() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let err = resolver.resolve(&dir, "./nomatch-noidx").unwrap_err();
        assert!(
            err.reason.contains("exports name a missing file"),
            "expected the package-entry failure, got {err:?}"
        );
    }

    #[test]
    fn dep_relative_directory_subpath_only_exports_falls_to_index_not_main_fields() {
        // resolve.exports' OTHER throw family: an exports map with only
        // subpath keys and no "." at all ('Missing "." specifier') is still a
        // truthy exports field, so mainFields never run — index probing does.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./subpath-only").unwrap();
        assert!(
            hit.ends_with("subpath-only/index.js"),
            "expected the index fallback, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_exact_extension_hit_stays_a_file_resolution() {
        // The equality gate: `./greet.js` resolves to the file it names even
        // with a same-named sibling story around it — the exact hit must never
        // be treated as a directory candidate (and skips the manifest read).
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./greet.js").unwrap();
        assert!(
            hit.ends_with("dist/greet.js"),
            "expected the exact file, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_falsy_exports_uses_main_fields() {
        // Vite gates on JS truthiness (`if (data.exports)`): exports: false
        // behaves like no exports field at all.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./falsy-exports").unwrap();
        assert!(
            hit.ends_with("falsy-exports/m.js"),
            "expected the module entry, got {hit:?}"
        );
    }

    #[test]
    fn dep_relative_directory_bare_string_export_target_resolves() {
        // resolve.exports accepts any string target and Vite path.joins it,
        // so a sloppy '"exports": "lib.js"' resolves the file — it must not
        // be read as a bare package name.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/deprelative/node_modules/dep/dist");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/deprelative");
        let resolver = native_resolver(&root);
        let hit = resolver.resolve(&dir, "./bare-target").unwrap();
        assert!(
            hit.ends_with("bare-target/lib.js"),
            "expected the bare-string entry, got {hit:?}"
        );
    }

    #[test]
    fn honors_custom_resolve_extensions() {
        // resolve.extensions replaces the default probe list (Vite semantics):
        // a `.vue` file is only reachable once the caller supplies the extension.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/extensions");
        let default = native_resolver(&dir);
        assert!(
            default.resolve(&dir, "./Widget").is_err(),
            "default extensions must not resolve a .vue file",
        );
        let custom = OjResolver::with_settings(
            &dir,
            ResolveSettings {
                conditions: ["import", "default"].map(String::from).to_vec(),
                extensions: Some(vec![".vue".to_string()]),
                ..ResolveSettings::default()
            },
        );
        assert!(
            custom
                .resolve(&dir, "./Widget")
                .unwrap()
                .ends_with("Widget.vue"),
            "custom .vue extension should resolve",
        );
    }

    #[test]
    fn honors_main_fields_override() {
        // mf-pkg ships both `module` (esm.js) and `main` (cjs.js). The default
        // ordering prefers module; forcing mainFields:["main"] must pick main.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/mainfields");
        let default = native_resolver(&dir);
        assert!(
            default.resolve(&dir, "mf-pkg").unwrap().ends_with("esm.js"),
            "default mainFields prefers module",
        );
        let main_first = OjResolver::with_settings(
            &dir,
            ResolveSettings {
                conditions: ["import", "default"].map(String::from).to_vec(),
                main_fields: Some(vec!["main".to_string()]),
                ..ResolveSettings::default()
            },
        );
        assert!(
            main_first
                .resolve(&dir, "mf-pkg")
                .unwrap()
                .ends_with("cjs.js"),
            "mainFields:[main] must pick the main entry",
        );
    }

    // Vite's resolvePackageEntry always falls back to `pkg.main` after the
    // mainFields walk, so its DEFAULT_MAIN_FIELDS list omits "main" entirely.
    // Adopting that list verbatim into oxc_resolver (no such fallback) made a
    // package whose ONLY entry is `main` unresolvable — e.g. a linked
    // workspace package with `"main": "src/x.ts"` and no index file.
    #[test]
    fn a_vite_shaped_main_fields_list_still_falls_back_to_main() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pkg = root.join("node_modules/@acme/parser");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"@acme/parser","main":"src/parse.ts"}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("src/parse.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(root.join("package.json"), r#"{"name":"app"}"#).unwrap();
        // Vite's DEFAULT_MAIN_FIELDS, as the extractor adopts them.
        let vite_shaped = OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: ["import", "default"].map(String::from).to_vec(),
                main_fields: Some(
                    ["browser", "module", "jsnext:main", "jsnext"]
                        .map(String::from)
                        .to_vec(),
                ),
                ..ResolveSettings::default()
            },
        );
        assert!(
            vite_shaped
                .resolve(root, "@acme/parser")
                .unwrap()
                .ends_with("parse.ts"),
            "a main-only package must resolve under Vite's main-less mainFields",
        );
        // The fallback is LAST: a list preferring `module` still picks it over main.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/mainfields");
        let module_first = OjResolver::with_settings(
            &dir,
            ResolveSettings {
                conditions: ["import", "default"].map(String::from).to_vec(),
                main_fields: Some(vec!["module".to_string()]),
                ..ResolveSettings::default()
            },
        );
        assert!(
            module_first
                .resolve(&dir, "mf-pkg")
                .unwrap()
                .ends_with("esm.js"),
            "the appended main fallback must not outrank the user's fields",
        );
    }

    #[test]
    #[cfg(unix)]
    fn preserve_symlinks_controls_realpath() {
        use std::os::unix::fs::symlink;
        // A linked package dir: real files at `real/`, imported through `link/`.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("index.js"), "export default 1;\n").unwrap();
        symlink(&real, root.join("link")).unwrap();
        let conds = ["import", "default"].map(String::from).to_vec();

        // Default follows symlinks: the resolved path lands in the real dir.
        let resolved = OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: conds.clone(),
                ..ResolveSettings::default()
            },
        )
        .resolve(root, "./link/index.js")
        .unwrap();
        assert!(
            resolved.starts_with(std::fs::canonicalize(&real).unwrap()),
            "default realpaths through the symlink: {resolved:?}",
        );

        // preserveSymlinks keeps the symlink location instead of realpathing.
        let preserved = OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: conds,
                preserve_symlinks: true,
                ..ResolveSettings::default()
            },
        )
        .resolve(root, "./link/index.js")
        .unwrap();
        assert!(
            preserved.to_string_lossy().contains("link"),
            "preserveSymlinks keeps the symlink path: {preserved:?}",
        );
    }

    // oj standing in for vite-tsconfig-paths maps as the plugin maps: the
    // longest text ahead of the `*` first and keys without one last (`@/*`
    // ahead of `@/x`, where Vite's own resolver takes the exact key), each
    // target resolved as Vite resolves a path, a declaration file no answer.
    #[test]
    fn the_stand_in_maps_in_vite_tsconfig_paths_order() {
        let (_tmp, root) = tree(EXACT_AND_STAR);
        let m = root.join("src/m.ts");
        let src = root.join("src");
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(stand_in.resolve_from(&m, "@/x").unwrap(), src.join("x.ts"));
        assert_eq!(
            stand_in.resolve_from(&m, "@/client").unwrap(),
            src.join("client.ts"),
            "`@/*` ahead of the exact key, whose declaration file is no answer"
        );
        assert_eq!(
            stand_in.resolve_from(&m, "events").unwrap(),
            src.join("events.ts"),
            "an exact key, after every `*` key"
        );
        assert!(
            stand_in.resolve(&src, "@/x").is_err(),
            "the plugin answers nothing without an importer file"
        );
        assert!(
            stand_in.resolve_from(&m, "@/missing").is_err(),
            "a key that maps to no file: passed on, and vite:resolve applies no paths"
        );
        use TsconfigAnswer::*;
        assert_eq!(
            stand_in.tsconfig_answer(&m, "@/x", false),
            File(src.join("x.ts"))
        );
        assert_eq!(
            stand_in.tsconfig_answer(&m, "@/x?raw", false),
            File(PathBuf::from(format!("{}?raw", src.join("x.ts").display()))),
            "the query stays on the file, as the plugin re-attaches it"
        );
        assert_eq!(stand_in.tsconfig_answer(&m, "react", false), Bundler);
        assert_eq!(
            stand_in.tsconfig_answer(&m, "./a", false),
            Bundler,
            "a relative import is never the plugin's"
        );
    }

    // The plugin applies a tsconfig to the importers it includes, TypeScript
    // files unless `allowJs` (or a jsconfig) says any module; a project
    // reference's `include` picks it for its files; the config of a parent
    // directory is tried after the importer's own directory's.
    #[test]
    fn the_stand_in_applies_a_tsconfig_to_the_importers_it_includes() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./tsconfig.node.json" }, { "path": "./tsconfig.app.json" }] }"#,
            ),
            ("tsconfig.node.json", r#"{ "include": ["vite.config.ts"] }"#),
            (
                "tsconfig.app.json",
                r#"{ "include": ["src"], "exclude": ["src/generated"], "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            (
                "packages/lib/tsconfig.json",
                r#"{ "compilerOptions": { "allowJs": true, "baseUrl": ".", "paths": { "~/*": ["./lib/*"] } } }"#,
            ),
            ("packages/lib/lib/util.ts", ""),
            ("packages/lib/entry.js", ""),
            ("packages/lib/deep/m.ts", ""),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            ("src/m.js", ""),
            ("src/generated/g.ts", ""),
            ("other/m.ts", ""),
            ("vite.config.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let src = root.join("src");
        assert_eq!(
            stand_in.resolve_from(&src.join("m.ts"), "@/a").unwrap(),
            src.join("a.ts"),
            "the reference whose include holds the importer"
        );
        for (importer, why) in [
            ("src/m.js", "a JavaScript importer without allowJs"),
            ("src/generated/g.ts", "an excluded importer"),
            ("other/m.ts", "an importer no project includes"),
            ("vite.config.ts", "a project without paths or baseUrl"),
        ] {
            assert!(
                stand_in.resolve_from(&root.join(importer), "@/a").is_err(),
                "{why}"
            );
        }
        let lib = root.join("packages/lib");
        assert_eq!(
            stand_in
                .resolve_from(&lib.join("entry.js"), "~/util")
                .unwrap(),
            lib.join("lib/util.ts"),
            "any module under allowJs"
        );
        assert_eq!(
            stand_in
                .resolve_from(&lib.join("deep/m.ts"), "lib/util")
                .unwrap(),
            lib.join("lib/util.ts"),
            "baseUrl after the paths, from a parent directory's tsconfig"
        );
        assert!(
            stand_in
                .resolve_from(&lib.join("deep/m.ts"), "@/a")
                .is_err(),
            "the nearest project applies and maps nothing: the search ends"
        );
    }

    // `paths` written in an extended config are relative to that config's
    // directory (TypeScript's rule, which the plugin follows through
    // tsconfck); `baseUrl`, when set, anchors them instead.
    #[test]
    fn the_stand_in_anchors_paths_where_they_are_written() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "extends": "./config/tsconfig.base.json" }"#,
            ),
            (
                "config/tsconfig.base.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["../src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&root.join("src/m.ts"), "@/a")
                .unwrap(),
            root.join("src/a.ts")
        );
    }

    fn stand_in_with_projects(root: &Path, projects: &[&str]) -> OjResolver {
        OjResolver::with_settings(
            root,
            ResolveSettings {
                conditions: vec!["import".to_string()],
                tsconfig_paths: TsconfigPaths::PluginStandIn,
                tsconfig_projects: Some(projects.iter().map(PathBuf::from).collect()),
                ..ResolveSettings::default()
            },
        )
    }

    // The plugin's `projects` option names its projects (the files and
    // their references) in place of discovery: a jsconfig with a `baseUrl`
    // beside the root tsconfig or in a subdirectory, which discovery would
    // try first (and which answers for every importer with nothing), is
    // not a project under `projects: ["./tsconfig.json"]`.
    #[test]
    fn the_stand_in_takes_the_plugins_projects_option_over_discovery() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            (
                "jsconfig.json",
                r#"{ "compilerOptions": { "baseUrl": "./lib" } }"#,
            ),
            (
                "src/legacy/jsconfig.json",
                r#"{ "compilerOptions": { "baseUrl": "." } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            ("src/legacy/m.ts", ""),
            ("lib/a.ts", ""),
        ]);
        let discovered = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let m = root.join("src/m.ts");
        assert!(
            discovered.resolve_from(&m, "@/a").is_err(),
            "discovery: the root jsconfig (first by name) applies and maps nothing"
        );
        assert_eq!(
            discovered.resolve_from(&m, "a").unwrap(),
            root.join("lib/a.ts"),
            "discovery: the root jsconfig's baseUrl"
        );
        assert!(
            discovered
                .resolve_from(&root.join("src/legacy/m.ts"), "@/a")
                .is_err(),
            "discovery: the nearer jsconfig ends the search"
        );
        let listed = stand_in_with_projects(&root, &["./tsconfig.json"]);
        assert_eq!(
            listed.resolve_from(&m, "@/a").unwrap(),
            root.join("src/a.ts")
        );
        assert_eq!(
            listed
                .resolve_from(&root.join("src/legacy/m.ts"), "@/a")
                .unwrap(),
            root.join("src/a.ts"),
            "no jsconfig is a project"
        );
        assert!(
            listed.resolve_from(&m, "a").is_err(),
            "the root jsconfig's baseUrl is not consulted"
        );
        assert_eq!(
            listed.tsconfig_answer(&root.join("src/legacy/m.ts"), "@/a", false),
            TsconfigAnswer::File(root.join("src/a.ts"))
        );
        // A directory names its tsconfig.json; the listed file's
        // references are projects too.
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./tsconfig.app.json" }] }"#,
            ),
            (
                "tsconfig.app.json",
                r#"{ "include": ["src"], "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
        ]);
        let listed = stand_in_with_projects(&root, &["."]);
        assert_eq!(
            listed.resolve_from(&root.join("src/m.ts"), "@/a").unwrap(),
            root.join("src/a.ts")
        );
    }

    // The plugin filters importers by extension and the tsconfig's
    // `include`: from the file, a `.tsx` importer under an `include` of
    // `.tsx` files maps and a `.js` one without `allowJs` does not, nor a
    // stylesheet's `url()` (a `.css` importer is not applicable); the
    // directory alone is no importer, and the plugin answers nothing
    // without one.
    #[test]
    fn the_stand_in_judges_the_importer_file() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "include": ["src/**/*.tsx"], "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.tsx", ""),
            ("src/m.js", ""),
            ("src/a.css", ""),
            ("src/x.png", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let src = root.join("src");
        assert_eq!(
            stand_in.resolve_from(&src.join("m.tsx"), "@/a").unwrap(),
            src.join("a.ts")
        );
        assert!(
            stand_in.resolve(&src, "@/a").is_err(),
            "no importer file: the plugin answers nothing"
        );
        assert!(
            stand_in.resolve_from(&src.join("m.js"), "@/a").is_err(),
            "a JavaScript importer without allowJs"
        );
        assert!(
            stand_in
                .resolve_from(&src.join("a.css"), "@/x.png")
                .is_err(),
            "a sheet's url(@/x.png): a `.css` importer is not the plugin's"
        );
        assert!(
            stand_in.resolve(&src, "@/x.png").is_err(),
            "a sheet's url resolved from its directory alone maps nothing"
        );
    }

    // A tsconfig tsconfck cannot parse is dropped as the plugin drops it
    // (it logs the file and goes on with the other projects), and the
    // stand-in records the file and the cause for the dev server's line.
    // The record is per project file, the cause names the file at fault,
    // and a change that mends the file clears it with the cache.
    #[test]
    fn the_stand_in_names_the_configs_it_drops() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("jsconfig.json", r#"{ "extends": "./missing.json" }"#),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let m = root.join("src/m.ts");
        assert_eq!(
            stand_in.resolve_from(&m, "@/a").unwrap(),
            root.join("src/a.ts"),
            "the valid tsconfig still maps"
        );
        let errors = stand_in.tsconfig_errors();
        assert_eq!(errors.len(), 1, "one failure, the jsconfig's: {errors:?}");
        assert_eq!(errors[0].file, root.join("jsconfig.json"));
        assert_eq!(
            errors[0].cause,
            format!(
                "failed to resolve \"extends\":\"./missing.json\" in {}",
                root.join("jsconfig.json").display()
            )
        );
        // Mended, and the cache dropped as a config edit drops it.
        std::fs::write(root.join("jsconfig.json"), "{}").unwrap();
        stand_in.clear_cache();
        assert!(
            stand_in.tsconfig_errors().is_empty(),
            "the mended jsconfig is a project again"
        );
        assert!(
            moded(&root, TsconfigPaths::Plugin, &[])
                .tsconfig_errors()
                .is_empty(),
            "no stand-in, nothing read"
        );

        // A file that is not JSON, and a solution whose reference is missing:
        // the solution is the failing project, the cause names the reference.
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./tsconfig.app.json" }] }"#,
            ),
            ("src/jsconfig.json", "{ oops"),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert!(stand_in
            .resolve_from(&root.join("src/m.ts"), "@/a")
            .is_err());
        let errors = stand_in.tsconfig_errors();
        let mut files: Vec<&Path> = errors.iter().map(|e| e.file.as_path()).collect();
        files.sort();
        assert_eq!(
            files,
            [root.join("src/jsconfig.json"), root.join("tsconfig.json")]
                .iter()
                .map(PathBuf::as_path)
                .collect::<Vec<_>>(),
            "{errors:?}"
        );
        for error in &errors {
            let at_fault = if error.file.ends_with("tsconfig.json") {
                root.join("tsconfig.app.json")
            } else {
                error.file.clone()
            };
            assert!(
                error
                    .cause
                    .starts_with(&format!("parsing {} failed: ", at_fault.display())),
                "tsconfck's PARSE_FILE wording, naming the file at fault: {error:?}"
            );
        }
        // The plugin's `projects` option names a file that is not there.
        let listed = stand_in_with_projects(&root, &["./tsconfig.node.json"]);
        let errors = listed.tsconfig_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].file, root.join("tsconfig.node.json"));
    }

    // The line the dev server prints names a dropped config once per
    // discovery, whichever resolver of the root asks first (each reports
    // after its construction), and again once a config change drops the
    // discovery; the list itself stays readable.
    #[test]
    fn a_dropped_config_is_reported_once_per_discovery() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("bad/tsconfig.json", "{ not json"),
            ("src/m.ts", ""),
        ]);
        let one = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let other = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let reported = one.unreported_tsconfig_errors();
        assert_eq!(reported.len(), 1, "{reported:?}");
        assert_eq!(reported[0].file, root.join("bad/tsconfig.json"));
        assert!(
            other.unreported_tsconfig_errors().is_empty(),
            "the other resolver of the root shares the discovery, reported once"
        );
        assert!(one.unreported_tsconfig_errors().is_empty());
        assert_eq!(one.tsconfig_errors().len(), 1, "the list itself stays");
        assert!(one.clear_cache_for([root.join("bad/tsconfig.json").as_path()]));
        assert_eq!(
            other.unreported_tsconfig_errors().len(),
            1,
            "due again once a change drops the discovery"
        );
        assert!(
            moded(&root, TsconfigPaths::Plugin, &[])
                .unreported_tsconfig_errors()
                .is_empty(),
            "no stand-in, nothing to report"
        );
    }

    // A config found as a project and reached as another's reference files
    // its own references whichever came first: with the plugin, what gets
    // filed depends on which parse finishes first. A config whose own
    // reference is missing is no project of its own but still one as a
    // reference, as tsconfck parses a reference as far as its `extends`.
    #[test]
    fn a_discovered_config_files_its_references_whatever_the_order() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                concat!(
                    r#"{ "files": [], "references": "#,
                    r#"[{ "path": "./packages/a" }, { "path": "./packages/b" }] }"#
                ),
            ),
            (
                "packages/a/tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./tsconfig.app.json" }] }"#,
            ),
            (
                "packages/a/tsconfig.app.json",
                concat!(
                    r#"{ "include": ["src"], "#,
                    r#""compilerOptions": { "paths": { "@a/*": ["./src/*"] } } }"#
                ),
            ),
            ("packages/a/src/m.ts", ""),
            ("packages/a/src/x.ts", ""),
            (
                "packages/b/tsconfig.json",
                concat!(
                    r#"{ "references": [{ "path": "./missing.json" }], "#,
                    r#""compilerOptions": { "paths": { "@b/*": ["./src/*"] } } }"#
                ),
            ),
            ("packages/b/src/m.ts", ""),
            ("packages/b/src/x.ts", ""),
        ]);
        let a = root.join("packages/a/src/m.ts");
        let b = root.join("packages/b/src/m.ts");
        for projects in [
            ["./tsconfig.json", "./packages/a", "./packages/b"],
            ["./packages/b", "./packages/a", "./tsconfig.json"],
        ] {
            let stand_in = stand_in_with_projects(&root, &projects);
            assert_eq!(
                stand_in.resolve_from(&a, "@a/x").unwrap(),
                root.join("packages/a/src/x.ts"),
                "a's own reference, listed {projects:?}"
            );
            assert_eq!(
                stand_in.resolve_from(&b, "@b/x").unwrap(),
                root.join("packages/b/src/x.ts"),
                "b as the root's reference, listed {projects:?}"
            );
            let errors = stand_in.tsconfig_errors();
            assert_eq!(errors.len(), 1, "b's own parse fails once: {errors:?}");
            assert_eq!(errors[0].file, root.join("packages/b/tsconfig.json"));
        }
        let discovered = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            discovered.resolve_from(&a, "@a/x").unwrap(),
            root.join("packages/a/src/x.ts")
        );
    }

    // The plugin reads its `projects` option through a `Set`: two spellings
    // of one file (the directory, the file) name one project, which a
    // missing reference fails once and for good, never on the second
    // spelling's turn; and the resolvers of either list share one stand-in.
    #[test]
    fn two_spellings_of_a_project_name_it_once() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "b/tsconfig.json",
                concat!(
                    r#"{ "references": [{ "path": "./missing.json" }], "#,
                    r#""compilerOptions": { "paths": { "@b/*": ["./src/*"] } } }"#
                ),
            ),
            ("b/src/m.ts", ""),
            ("b/src/x.ts", ""),
        ]);
        let twice = stand_in_with_projects(&root, &["./b", "./b/tsconfig.json"]);
        let once = stand_in_with_projects(&root, &["./b"]);
        assert!(
            std::sync::Arc::ptr_eq(&twice.stand_in, &once.stand_in),
            "one list of files, one stand-in"
        );
        assert!(
            twice
                .resolve_from(&root.join("b/src/m.ts"), "@b/x")
                .is_err(),
            "a config whose reference is missing is no project"
        );
        let errors = twice.tsconfig_errors();
        assert_eq!(errors.len(), 1, "its parse fails once: {errors:?}");
        assert_eq!(errors[0].file, root.join("b/tsconfig.json"));
    }

    // Every resolver of a root shares the stand-in's discovery, and a clear
    // for a change drops it only when the change can reach a config: an
    // edit of the tsconfig, cleared through one resolver, is what the other
    // maps by next; an edit of a module keeps the projects as discovered,
    // the per-importer match included.
    #[test]
    fn the_stand_in_shares_its_discovery_and_drops_it_for_a_config_change() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            ("lib/a.ts", ""),
        ]);
        let m = root.join("src/m.ts");
        let one = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let other = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(one.resolve_from(&m, "@/a").unwrap(), root.join("src/a.ts"));
        assert_eq!(
            other.resolve_from(&m, "@/a").unwrap(),
            root.join("src/a.ts")
        );

        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@/*": ["./lib/*"] } } }"#,
        )
        .unwrap();
        assert!(
            !one.clear_cache_for([m.as_path()]),
            "a module's edit reaches no config"
        );
        assert_eq!(
            one.resolve_from(&m, "@/a").unwrap(),
            root.join("src/a.ts"),
            "the projects stay as discovered until a config changes"
        );
        assert!(
            one.clear_cache_for([root.join("tsconfig.json").as_path()]),
            "the tsconfig's edit drops the projects"
        );
        assert_eq!(
            other.resolve_from(&m, "@/a").unwrap(),
            root.join("lib/a.ts"),
            "the other resolver of the root shares the discovery, and the clear"
        );
        assert_eq!(one.resolve_from(&m, "@/a").unwrap(), root.join("lib/a.ts"));

        // A tsconfig in a new directory applies by name alone; a package's
        // edit reaches none.
        assert!(!one.clear_cache_for([root.join("package.json").as_path()]));
        assert!(one.clear_cache_for([root.join("pkg/tsconfig.json").as_path()]));
        assert!(one.clear_cache_for([root.join("pkg/jsconfig.json").as_path()]));
        assert!(one.clear_cache_for([root.join("tsconfig.app.json").as_path()]));
        assert!(
            !moded(&root, TsconfigPaths::Plugin, &[])
                .clear_cache_for([root.join("tsconfig.json").as_path()]),
            "no stand-in, no discovery to drop"
        );
    }

    // A change to a file the discovery read under another name (a base an
    // `extends` leads to), or to a directory above one, reaches the
    // projects; so does a base that was missing when the discovery looked
    // for it. An importer the edited config no longer includes is matched
    // again after the clear, not before.
    #[test]
    fn the_stand_in_rereads_for_the_files_its_configs_lead_to() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            ("tsconfig.json", r#"{ "extends": "./config/base.json" }"#),
            (
                "config/base.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["../src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            ("other/m.ts", ""),
        ]);
        let m = root.join("src/m.ts");
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in.resolve_from(&m, "@/a").unwrap(),
            root.join("src/a.ts")
        );
        assert_eq!(
            stand_in
                .resolve_from(&root.join("other/m.ts"), "@/a")
                .unwrap(),
            root.join("src/a.ts")
        );
        std::fs::write(
            root.join("config/base.json"),
            r#"{ "include": ["../other"], "compilerOptions": { "paths": { "@/*": ["../src/*"] } } }"#,
        )
        .unwrap();
        assert!(
            stand_in
                .resolve_from(&root.join("other/m.ts"), "@/a")
                .is_ok(),
            "the importer's match is kept until a clear"
        );
        assert!(
            stand_in.clear_cache_for([root.join("config/base.json").as_path()]),
            "a base the tsconfig extends, by the path the discovery read"
        );
        assert!(
            stand_in.resolve_from(&m, "@/a").is_err(),
            "src/m.ts is no longer included"
        );
        assert_eq!(
            stand_in
                .resolve_from(&root.join("other/m.ts"), "@/a")
                .unwrap(),
            root.join("src/a.ts")
        );
        assert!(
            stand_in.clear_cache_for([root.join("config").as_path()]),
            "the directory above the base"
        );
        assert!(!stand_in.clear_cache_for([root.join("src").as_path()]));
        assert!(
            !stand_in.clear_cache_for([root.join("config/base.json").as_path()]),
            "nothing discovered yet: nothing to drop"
        );

        // The base goes missing: the project fails, and the base's return
        // (a create under a name that is no tsconfig's) mends it.
        assert!(stand_in
            .resolve_from(&root.join("other/m.ts"), "@/a")
            .is_ok());
        std::fs::remove_file(root.join("config/base.json")).unwrap();
        assert!(stand_in.clear_cache_for([root.join("config/base.json").as_path()]));
        assert_eq!(stand_in.tsconfig_errors().len(), 1);
        std::fs::write(
            root.join("config/base.json"),
            r#"{ "compilerOptions": { "paths": { "@/*": ["../src/*"] } } }"#,
        )
        .unwrap();
        assert!(
            stand_in.clear_cache_for([root.join("config/base.json").as_path()]),
            "the base the discovery looked for and missed"
        );
        assert!(stand_in.tsconfig_errors().is_empty());
        assert_eq!(
            stand_in.resolve_from(&m, "@/a").unwrap(),
            root.join("src/a.ts")
        );
    }

    // A root tsconfig oxc cannot load (an `extends` of a missing file) fails
    // what reads it: Vite's own resolver, with `resolve.tsconfigPaths`,
    // errors on every import. vite-tsconfig-paths drops the config and goes
    // on, and vite:resolve reads no tsconfig: standing in, oj resolves
    // `react` and `./a` and leaves `@/a` unmapped.
    #[test]
    fn a_root_tsconfig_that_does_not_load_fails_what_reads_it() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "extends": "./missing.json", "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            (
                "node_modules/react/package.json",
                r#"{"name":"react","main":"index.js"}"#,
            ),
            ("node_modules/react/index.js", ""),
        ]);
        let m = root.join("src/m.ts");
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in.resolve_from(&m, "react").unwrap(),
            root.join("node_modules/react/index.js")
        );
        assert_eq!(
            stand_in.resolve_from(&m, "./a").unwrap(),
            root.join("src/a.ts")
        );
        let unmapped = stand_in.resolve_from(&m, "@/a").unwrap_err();
        assert!(
            !unmapped.reason.contains("missing.json"),
            "passed on, not failed on the tsconfig: {unmapped}"
        );
        assert_eq!(
            stand_in.tsconfig_errors().len(),
            1,
            "the dropped config is on record"
        );
        let native = moded(&root, TsconfigPaths::Native, &[]);
        let failure = native.resolve_from(&m, "react").unwrap_err();
        assert!(
            failure.reason.contains("missing.json"),
            "Vite's own resolver fails on the tsconfig it reads: {failure}"
        );
        let both = moded(&root, TsconfigPaths::PluginStandInNative, &[]);
        assert!(
            both.resolve_from(&m, "react")
                .unwrap_err()
                .reason
                .contains("missing.json"),
            "what the stand-in passes on reaches Vite's own resolver"
        );
    }

    // Discovery is bounded as the plugin's: the tsconfigs under the
    // workspace root (Vite's searchForWorkspaceRoot: the nearest workspace
    // marker, else the package root), none above it, none under a
    // node_modules.
    #[test]
    fn the_stand_in_discovers_projects_under_the_workspace_root_alone() {
        let (_tmp, top) = tree(&[
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./lib/*"] } } }"#,
            ),
            ("lib/a.ts", ""),
            ("app/package.json", "{}"),
            (
                "app/tsconfig.json",
                r#"{ "include": ["src"], "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("app/src/a.ts", ""),
            ("app/src/m.ts", ""),
            ("app/other/m.ts", ""),
            (
                "app/node_modules/pkg/tsconfig.json",
                r##"{ "compilerOptions": { "paths": { "#/*": ["./lib/*"] } } }"##,
            ),
            ("app/node_modules/pkg/lib/x.ts", ""),
            ("app/node_modules/pkg/src/m.ts", ""),
        ]);
        let app = top.join("app");
        let stand_in = moded(&app, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in.resolve_from(&app.join("src/m.ts"), "@/a").unwrap(),
            app.join("src/a.ts")
        );
        assert!(
            stand_in
                .resolve_from(&app.join("other/m.ts"), "@/a")
                .is_err(),
            "the tsconfig above the package root is not consulted"
        );
        assert!(
            stand_in
                .resolve_from(&app.join("node_modules/pkg/src/m.ts"), "#/x")
                .is_err(),
            "a tsconfig under node_modules is no project"
        );
        // A workspace marker above the root takes the search up to it.
        let (_tmp, top) = tree(&[
            ("pnpm-workspace.yaml", "packages:\n  - packages/*\n"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@shared/*": ["./shared/*"] } } }"#,
            ),
            ("shared/x.ts", ""),
            ("packages/web/package.json", "{}"),
            ("packages/web/src/m.ts", ""),
        ]);
        let web = top.join("packages/web");
        let stand_in = moded(&web, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&web.join("src/m.ts"), "@shared/x")
                .unwrap(),
            top.join("shared/x.ts")
        );
    }

    // `baseUrl`, `include`, `exclude` and `files` inherited through
    // `extends` from a config in another directory are anchored where they
    // are written, as TypeScript (and tsconfck) anchor them: a monorepo
    // base's `baseUrl: "."` resolves from the base's directory, its
    // `include: ["src"]` includes nothing under the extending app.
    #[test]
    fn the_stand_in_anchors_inherited_options_at_the_config_that_writes_them() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.base.json",
                r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@shared/*": ["packages/shared/src/*"] } } }"#,
            ),
            (
                "apps/web/tsconfig.json",
                r#"{ "extends": "../../tsconfig.base.json", "include": ["src"] }"#,
            ),
            ("packages/shared/src/x.ts", ""),
            ("apps/web/src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let m = root.join("apps/web/src/m.ts");
        assert_eq!(
            stand_in.resolve_from(&m, "packages/shared/src/x").unwrap(),
            root.join("packages/shared/src/x.ts"),
            "the inherited baseUrl, at the base"
        );
        assert_eq!(
            stand_in.resolve_from(&m, "@shared/x").unwrap(),
            root.join("packages/shared/src/x.ts"),
            "the inherited paths, at the inherited baseUrl"
        );
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            ("tsconfig.base.json", r#"{ "include": ["src"] }"#),
            (
                "apps/web/tsconfig.json",
                r#"{ "extends": "../../tsconfig.base.json", "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("apps/web/src/a.ts", ""),
            ("apps/web/src/m.ts", ""),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert!(
            stand_in
                .resolve_from(&root.join("apps/web/src/m.ts"), "@/a")
                .is_err(),
            "the inherited include names the base's src, not the app's"
        );
    }

    // A referenced project answers for the importers under its own
    // directory, wherever the referrer is.
    #[test]
    fn the_stand_in_files_a_referenced_project_under_its_own_directory() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "packages/a/tsconfig.json",
                r#"{ "references": [{ "path": "../b/tsconfig.build.json" }], "compilerOptions": { "paths": { "@a/*": ["./src/*"] } } }"#,
            ),
            (
                "packages/b/tsconfig.build.json",
                r#"{ "compilerOptions": { "paths": { "@b/*": ["./src/*"] } } }"#,
            ),
            ("packages/b/src/x.ts", ""),
            ("packages/b/src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&root.join("packages/b/src/m.ts"), "@b/x")
                .unwrap(),
            root.join("packages/b/src/x.ts")
        );
    }

    // `include` entries as the plugin globs them: `.` and `./` are the
    // config's directory (everything), `src/` the directory; an empty
    // `include` includes nothing and an empty `exclude` excludes nothing
    // (the defaults apply only to an absent field).
    #[test]
    fn the_stand_in_globs_include_and_exclude_as_the_plugin_does() {
        let config = |include: &str, exclude: &str| {
            let fields: Vec<String> = [("include", include), ("exclude", exclude)]
                .into_iter()
                .filter(|(_, value)| !value.is_empty())
                .map(|(key, value)| format!("\"{key}\": {value}, "))
                .collect();
            format!(
                "{{ {}\"compilerOptions\": {{ \"paths\": {{ \"@/*\": [\"./src/*\"] }} }} }}",
                fields.concat()
            )
        };
        for (include, exclude, maps, under_node_modules, why) in [
            (r#"["."]"#, "", true, false, "`.` is the directory"),
            (r#"["./"]"#, "", true, false, "`./` is the directory"),
            (
                r#"["src/"]"#,
                "",
                true,
                false,
                "a directory with a trailing slash",
            ),
            (r#"["src/**/*.ts"]"#, "", true, false, "a glob"),
            ("[]", "", false, false, "an empty include includes nothing"),
            (
                "",
                "[]",
                true,
                true,
                "an empty exclude lets node_modules through",
            ),
            (
                "",
                "",
                true,
                false,
                "the default exclude keeps node_modules out",
            ),
        ] {
            let (_tmp, root) = tree(&[
                ("package.json", "{}"),
                ("tsconfig.json", &config(include, exclude)),
                ("src/a.ts", ""),
                ("src/m.ts", ""),
                ("node_modules/pkg/m.ts", ""),
            ]);
            let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
            assert_eq!(
                stand_in.resolve_from(&root.join("src/m.ts"), "@/a").is_ok(),
                maps,
                "{why}: include {include:?}, exclude {exclude:?}"
            );
            assert_eq!(
                stand_in
                    .resolve_from(&root.join("node_modules/pkg/m.ts"), "@/a")
                    .is_ok(),
                under_node_modules,
                "{why}: include {include:?}, exclude {exclude:?}, from node_modules"
            );
        }
    }

    // tsconfck rebases an inherited `include` or `exclude` onto the
    // extending config (`../**/*` for a base in the parent directory), and
    // the plugin matches the importer's path relative to that config
    // against it: an importer under the child (`./src/m.ts`) matches no
    // `../` glob, and one outside the child never reaches the project (the
    // plugin tries the projects of the importer's directory and its
    // parents), so the project applies to no importer; an inherited
    // exclusion of node_modules leaves the child's node_modules in.
    // (TypeScript anchors both at the base; the plugin is what runs.)
    #[test]
    fn the_stand_in_rebases_inherited_include_and_exclude_as_tsconfck_does() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            ("tsconfig.base.json", r#"{ "include": ["**/*"] }"#),
            (
                "app/tsconfig.json",
                r#"{ "extends": "../tsconfig.base.json", "compilerOptions": { "paths": { "~/*": ["./src/*"] } } }"#,
            ),
            ("app/src/a.ts", ""),
            ("app/src/m.ts", ""),
            ("other/x.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert!(
            stand_in
                .resolve_from(&root.join("app/src/m.ts"), "~/a")
                .is_err(),
            "an importer under the child matches no `../**/*`"
        );
        assert!(
            stand_in
                .resolve_from(&root.join("other/x.ts"), "~/a")
                .is_err(),
            "an importer outside the child never reaches the project"
        );

        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.base.json",
                r#"{ "exclude": ["**/node_modules"] }"#,
            ),
            (
                "app/tsconfig.json",
                r#"{ "extends": "../tsconfig.base.json", "include": ["."], "compilerOptions": { "paths": { "~/*": ["./src/*"] } } }"#,
            ),
            ("app/src/a.ts", ""),
            ("app/node_modules/pkg/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&root.join("app/node_modules/pkg/m.ts"), "~/a")
                .unwrap(),
            root.join("app/src/a.ts"),
            "the inherited exclude, rebased to `../**/node_modules`, leaves the child's node_modules in"
        );
    }

    // `include: []` beside `exclude: []` with no `outDir`: the plugin's
    // `getIncluder` has no glob to compile and includes every importer. An
    // `outDir` is an exclusion again, and the empty include includes
    // nothing.
    #[test]
    fn two_empty_lists_include_every_importer() {
        for (compiler, maps, why) in [
            ("", true, "no outDir"),
            (r#""outDir": "dist", "#, false, "an outDir"),
        ] {
            let (_tmp, root) = tree(&[
                ("package.json", "{}"),
                (
                    "tsconfig.json",
                    &format!(
                        r#"{{ "include": [], "exclude": [], "compilerOptions": {{ {compiler}"paths": {{ "@/*": ["./src/*"] }} }} }}"#
                    ),
                ),
                ("src/a.ts", ""),
                ("src/m.ts", ""),
                ("node_modules/pkg/m.ts", ""),
            ]);
            let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
            assert_eq!(
                stand_in.resolve_from(&root.join("src/m.ts"), "@/a").is_ok(),
                maps,
                "{why}"
            );
            assert_eq!(
                stand_in
                    .resolve_from(&root.join("node_modules/pkg/m.ts"), "@/a")
                    .is_ok(),
                maps,
                "{why}, from node_modules"
            );
        }
    }

    // A query comes off the id for the mapping and goes back on the file
    // (an exact key too); a key with two `*`s matches as the plugin's
    // regex does, each `*` of the target filled in turn.
    #[test]
    fn the_stand_in_keeps_a_query_and_fills_every_star() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "events": ["./src/events.ts"], "@/*/x/*": ["./src/*/*.ts"], "@/*": ["./src/*"] } } }"#,
            ),
            ("src/events.ts", ""),
            ("src/a.ts", ""),
            ("src/a/b.ts", ""),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let m = root.join("src/m.ts");
        assert_eq!(
            stand_in.resolve_from(&m, "events?raw").unwrap(),
            PathBuf::from(format!("{}?raw", root.join("src/events.ts").display()))
        );
        assert_eq!(
            stand_in.resolve_from(&m, "@/a?raw").unwrap(),
            PathBuf::from(format!("{}?raw", root.join("src/a.ts").display()))
        );
        assert_eq!(
            stand_in.resolve_from(&m, "@/a/x/b").unwrap(),
            root.join("src/a/b.ts"),
            "two stars"
        );
        assert_eq!(
            stand_in.tsconfig_answer(&m, "events?raw", false),
            TsconfigAnswer::File(PathBuf::from(format!(
                "{}?raw",
                root.join("src/events.ts").display()
            )))
        );
    }

    // With `resolve.tsconfigPaths` beside the plugin and no host, oj
    // stands in for the plugin first (its order, its importer filter) and
    // Vite's own resolver takes what it passes on.
    #[test]
    fn the_stand_in_ahead_of_vites_own_resolver() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/x": ["./src/a.ts"], "@/client": ["./src/client.d.ts"], "@/types": ["./src/types.d.ts"], "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/x.ts", ""),
            ("src/client.d.ts", ""),
            ("src/client.ts", ""),
            ("src/types.d.ts", ""),
            ("src/m.ts", ""),
        ]);
        let src = root.join("src");
        let m = src.join("m.ts");
        let both = moded(&root, TsconfigPaths::PluginStandInNative, &[]);
        assert_eq!(
            both.resolve_from(&m, "@/client").unwrap(),
            src.join("client.ts"),
            "the plugin's order, not Vite's exact key"
        );
        assert_eq!(
            both.resolve_from(&m, "@/types").unwrap(),
            src.join("types.d.ts"),
            "a declaration file the plugin passes on: Vite's own resolver serves it"
        );
        assert!(
            moded(&root, TsconfigPaths::PluginStandIn, &[])
                .resolve_from(&m, "@/types")
                .is_err(),
            "the stand-in alone passes it on, and vite:resolve applies no paths"
        );
        use TsconfigAnswer::*;
        assert_eq!(
            both.tsconfig_answer(&m, "@/client", false),
            File(src.join("client.ts"))
        );
        assert_eq!(
            both.tsconfig_answer(&m, "@/types", false),
            Bundler,
            "passed on to the bundler's own resolver"
        );
    }

    // `baseUrl: "${configDir}"`, the bare token (or with a slash), is the
    // config's directory, as tsconfck's `replaceTokens` reads it: the
    // `paths` anchored there and the `baseUrl` itself both resolve;
    // inherited, the token is still the extending config's directory.
    #[test]
    fn the_stand_in_reads_a_bare_config_dir_token_as_the_directory() {
        for base_url in ["${configDir}", "${configDir}/"] {
            let (_tmp, root) = tree(&[
                ("package.json", "{}"),
                (
                    "tsconfig.json",
                    &format!(
                        r#"{{ "compilerOptions": {{ "baseUrl": "{base_url}", "paths": {{ "@/*": ["src/*"] }} }} }}"#
                    ),
                ),
                ("src/a.ts", ""),
                ("src/m.ts", ""),
            ]);
            let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
            let m = root.join("src/m.ts");
            assert_eq!(
                stand_in.resolve_from(&m, "@/a").unwrap(),
                root.join("src/a.ts"),
                "paths at baseUrl {base_url:?}"
            );
            assert_eq!(
                stand_in.resolve_from(&m, "src/a").unwrap(),
                root.join("src/a.ts"),
                "baseUrl {base_url:?} itself"
            );
        }
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "base/tsconfig.base.json",
                r#"{ "compilerOptions": { "baseUrl": "${configDir}", "paths": { "@/*": ["src/*"] } } }"#,
            ),
            (
                "tsconfig.json",
                r#"{ "extends": "./base/tsconfig.base.json" }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        let m = root.join("src/m.ts");
        assert_eq!(
            stand_in.resolve_from(&m, "@/a").unwrap(),
            root.join("src/a.ts"),
            "the inherited token is the extending config's directory"
        );
        assert_eq!(
            stand_in.resolve_from(&m, "src/a").unwrap(),
            root.join("src/a.ts")
        );
    }

    // A config's own `include` entry reaches globrex as written and
    // matches as globrex matches (the plugin's `addCompiledGlob` and
    // `compileGlob`, verified against vite-tsconfig-paths 6.1.1): `src/*/`
    // is `./src/*//**`, whose doubled slash is optional; `src/**/` is
    // `./src/**//**`, which nothing matches; `src/./a` is literal; `?`
    // matches a slash; `**` glued to text is a `*`. An inherited entry is
    // rebased and normalized (tsconfck), a `${configDir}` entry made
    // relative again (`path.relative`), an `outDir` normalized (Vite's
    // `normalizePath`).
    #[test]
    fn the_stand_in_globs_an_own_entry_as_written() {
        let own = |include: &str| {
            format!(
                r#"{{ "include": {include}, "compilerOptions": {{ "paths": {{ "@/*": ["./src/*"] }} }} }}"#
            )
        };
        // (include, importers that map, importers that do not, why)
        let cases = [
            (
                r#"["src/*/"]"#,
                "src/a/m.ts src/a/b/m.ts",
                "src/m.ts",
                "`src/*/`: the doubled slash of `./src/*//**` is optional",
            ),
            (
                r#"["src/**/"]"#,
                "",
                "src/m.ts src/a/m.ts",
                "`src/**/`: `./src/**//**` matches nothing",
            ),
            (
                r#"["src/./a"]"#,
                "",
                "src/a/m.ts",
                "an own entry is not normalized",
            ),
            (
                r#"["src/a/../a"]"#,
                "",
                "src/a/m.ts",
                "an own entry is not normalized",
            ),
            (
                r#"["src?a"]"#,
                "src/a/m.ts",
                "src/m.ts",
                "`?` matches a slash",
            ),
            (
                r#"["src/**.ts", "lib"]"#,
                "src/m.ts lib/m.ts",
                "src/a/m.ts",
                "`**` glued to text is a `*`, and the entry stays in the list",
            ),
            (r#"["src/{a,b}"]"#, "src/a/m.ts", "src/m.ts", "alternatives"),
            (
                r#"["${configDir}/src/./a/"]"#,
                "src/a/m.ts",
                "src/m.ts",
                "a `${configDir}` entry comes back through `path.relative`, normalized",
            ),
            (
                r#"[""]"#,
                "src/m.ts lib/m.ts",
                "",
                "an empty entry is `.//**`, everything",
            ),
        ];
        for (include, mapping, not_mapping, why) in cases {
            let (_tmp, root) = tree(&[
                ("package.json", "{}"),
                ("tsconfig.json", &own(include)),
                ("src/a.ts", ""),
                ("src/m.ts", ""),
                ("src/a/m.ts", ""),
                ("src/a/b/m.ts", ""),
                ("lib/m.ts", ""),
            ]);
            let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
            let importers = mapping
                .split_whitespace()
                .map(|importer| (importer, true))
                .chain(
                    not_mapping
                        .split_whitespace()
                        .map(|importer| (importer, false)),
                );
            for (importer, maps) in importers {
                assert_eq!(
                    stand_in.resolve_from(&root.join(importer), "@/a").is_ok(),
                    maps,
                    "{why}: include {include}, importer {importer}"
                );
            }
        }
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "base/tsconfig.base.json",
                r#"{ "include": ["../src/./a"] }"#,
            ),
            (
                "tsconfig.json",
                r#"{ "extends": "./base/tsconfig.base.json", "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            ("src/a/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&root.join("src/a/m.ts"), "@/a")
                .unwrap(),
            root.join("src/a.ts"),
            "an inherited entry is rebased and normalized"
        );
        assert!(stand_in
            .resolve_from(&root.join("src/m.ts"), "@/a")
            .is_err());
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "outDir": "src/a/../a/", "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
            ("src/m.ts", ""),
            ("src/a/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&root.join("src/m.ts"), "@/a")
                .unwrap(),
            root.join("src/a.ts")
        );
        assert!(
            stand_in
                .resolve_from(&root.join("src/a/m.ts"), "@/a")
                .is_err(),
            "an outDir is normalized before it excludes"
        );
    }

    // The projects of one directory are tried in the plugin's order,
    // `localeCompare` on their file names: ICU's collation puts `app`
    // ahead of `Build` (case set aside at first) and `_` ahead of `.`,
    // where byte order has them the other way around.
    #[test]
    fn the_stand_in_orders_a_directorys_projects_as_locale_compare_does() {
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./tsconfig.Build.json" }, { "path": "./tsconfig.app.json" }] }"#,
            ),
            (
                "tsconfig.Build.json",
                r#"{ "include": ["src"], "compilerOptions": { "paths": { "@/*": ["./build/*"] } } }"#,
            ),
            (
                "tsconfig.app.json",
                r#"{ "include": ["src"], "compilerOptions": { "paths": { "@/*": ["./app/*"] } } }"#,
            ),
            ("build/a.ts", ""),
            ("app/a.ts", ""),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&root.join("src/m.ts"), "@/a")
                .unwrap(),
            root.join("app/a.ts"),
            "tsconfig.app.json ahead of tsconfig.Build.json"
        );
        let (_tmp, root) = tree(&[
            ("package.json", "{}"),
            (
                "tsconfig.json",
                r#"{ "include": ["src"], "references": [{ "path": "./tsconfig_x.json" }], "compilerOptions": { "paths": { "@/*": ["./main/*"] } } }"#,
            ),
            (
                "tsconfig_x.json",
                r#"{ "include": ["src"], "compilerOptions": { "paths": { "@/*": ["./x/*"] } } }"#,
            ),
            ("main/a.ts", ""),
            ("x/a.ts", ""),
            ("src/m.ts", ""),
        ]);
        let stand_in = moded(&root, TsconfigPaths::PluginStandIn, &[]);
        assert_eq!(
            stand_in
                .resolve_from(&root.join("src/m.ts"), "@/a")
                .unwrap(),
            root.join("x/a.ts"),
            "tsconfig_x.json ahead of tsconfig.json"
        );
    }
}
