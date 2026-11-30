// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The dev server's module graph: who imports whom, what each module accepts,
//! and the HMR timestamps that tell importers to re-fetch.

mod propagate;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub use propagate::{HmrDecision, UpdateTarget};

#[derive(Debug, Default)]
pub struct ModuleNode {
    pub importers: HashSet<PathBuf>,
    pub imports: HashSet<PathBuf>,
    pub is_self_accepting: bool,
    /// When this module was last invalidated by an HMR update (Vite's
    /// `lastHMRTimestamp`); 0 until the first update touches it. An importer
    /// re-fetched during HMR appends `?t=<timestamp>` to its import of a stamped
    /// module, so the browser loads the new version instead of its cached one.
    pub last_hmr_timestamp: u64,
    /// Whether the client already called `import.meta.hot.invalidate()` for the
    /// current update of this module (Vite's `lastHMRInvalidationReceived`): a
    /// second invalidate for the same update is ignored, and one for a module
    /// no update ever touched has nothing to escalate.
    pub last_hmr_invalidation_received: bool,
    /// When a file change last hard-invalidated this module (Vite's
    /// `lastInvalidationTimestamp`): a strictly increasing stamp, 0 until then.
    /// Part of the compile cache key, so the next request re-transforms it,
    /// and a compile already in flight cannot be served for it.
    pub last_invalidation_timestamp: u64,
    /// Dependencies this module accepts updates for via
    /// `import.meta.hot.accept(deps, cb)` (Vite's `acceptedHmrDeps`): an update
    /// of one of them stops here with this module as the boundary.
    pub accepted_hmr_deps: HashSet<PathBuf>,
    /// `import.meta.hot.acceptExports(names)` (Vite's `acceptedHmrExports`):
    /// the module is a boundary only for importers whose used bindings all
    /// fall inside this set; any other importer propagates past it.
    pub accepted_exports: Option<HashSet<String>>,
    /// Per imported module, the binding names this module uses from it
    /// (Vite's `importedBindings`); `*` marks namespace/dynamic use.
    pub imported_bindings: HashMap<PathBuf, HashSet<String>>,
    /// The imports this module names by a url that is not the node's path
    /// (`/src/a.md?raw` for `/src/a.md`), as (node path, url) pairs in the
    /// module's order, with every other url it names the same node by: the
    /// query says which module of the file the import is, so what asks for
    /// the import ahead of the module (a page's preload) asks for these,
    /// never the bare path.
    pub import_urls: Vec<(PathBuf, String)>,
}

#[derive(Debug, Default)]
pub struct ModuleGraph {
    modules: HashMap<PathBuf, ModuleNode>,
    /// The last `last_invalidation_timestamp` handed out.
    invalidation_stamp: u64,
}

impl ModuleGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ensure_module(&mut self, path: &Path) -> &mut ModuleNode {
        // Look the node up before allocating an owned key: the dev server
        // re-registers a module on every request, so it is nearly always there.
        if !self.modules.contains_key(path) {
            return self.modules.entry(path.to_path_buf()).or_default();
        }
        self.modules.get_mut(path).expect("module is present")
    }

    pub fn add_import(&mut self, importer: &Path, imported: &Path) {
        let imports = &mut self.ensure_module(importer).imports;
        if !imports.contains(imported) {
            imports.insert(imported.to_path_buf());
        }
        let importers = &mut self.ensure_module(imported).importers;
        if !importers.contains(importer) {
            importers.insert(importer.to_path_buf());
        }
    }

    pub fn set_self_accepting(&mut self, path: &Path, accepting: bool) {
        self.ensure_module(path).is_self_accepting = accepting;
    }

    pub fn set_accepted_deps(&mut self, path: &Path, deps: &[PathBuf]) {
        self.ensure_module(path).accepted_hmr_deps = deps.iter().cloned().collect();
    }

    /// Records the partial-accept list. The dev server re-registers a module
    /// on every request, so the unchanged case (compared borrowed, order-free)
    /// must not touch the heap — see tests/warm_path.rs.
    pub fn set_accepted_exports(&mut self, path: &Path, names: Option<&[String]>) {
        let unchanged = match (self.modules.get(path), names) {
            (Some(node), Some(v)) => node
                .accepted_exports
                .as_ref()
                .is_some_and(|set| set.len() == v.len() && v.iter().all(|n| set.contains(n))),
            (Some(node), None) => node.accepted_exports.is_none(),
            (None, None) => true,
            (None, Some(_)) => false,
        };
        if unchanged {
            return;
        }
        self.ensure_module(path).accepted_exports = names.map(|n| n.iter().cloned().collect());
    }

    /// Records the per-import used bindings from a re-scannable borrowed
    /// iterator; the unchanged case allocates nothing (warm_path.rs). The
    /// distinct-path count is an O(n²) scan, fine at import-list sizes.
    pub fn set_imported_bindings<'a, I>(&mut self, path: &Path, bindings: I)
    where
        I: Iterator<Item = (&'a Path, &'a [String])> + Clone,
    {
        let unchanged = self.modules.get(path).is_some_and(|node| {
            let map = &node.imported_bindings;
            let mut distinct = 0usize;
            for (idx, (p, names)) in bindings.clone().enumerate() {
                match map.get(p) {
                    Some(set)
                        if set.len() == names.len() && names.iter().all(|n| set.contains(n)) => {}
                    _ => return false,
                }
                if !bindings.clone().take(idx).any(|(prev, _)| prev == p) {
                    distinct += 1;
                }
            }
            distinct == map.len()
        });
        if unchanged {
            return;
        }
        self.ensure_module(path).imported_bindings = bindings
            .map(|(p, names)| (p.to_path_buf(), names.iter().cloned().collect()))
            .collect();
    }

    /// Records the url of each import as the module names it (see
    /// [`ModuleNode::import_urls`]) from a re-scannable borrowed iterator of
    /// (node path, url) pairs. The unchanged case is one pass against the
    /// stored pairs and allocates nothing, as [`Self::set_imported_bindings`]:
    /// every hand-out of a module re-records them, an eager glob's thousands
    /// of members included.
    pub fn set_import_urls<'a, I>(&mut self, path: &Path, urls: I)
    where
        I: Iterator<Item = (&'a Path, &'a str)> + Clone,
    {
        let bare = |p: &Path, url: &str| p.to_str() == Some(url);
        let unchanged = self.modules.get(path).is_some_and(|node| {
            // The stored pairs are the handed-over ones minus the nodes named
            // by their path alone, in order: a pair is the next stored one,
            // or such a node's.
            let mut stored = node.import_urls.iter().peekable();
            for (p, url) in urls.clone() {
                match stored.peek() {
                    Some((sp, surl)) if sp == p && surl == url => {
                        stored.next();
                    }
                    _ if bare(p, url) => {}
                    _ => return false,
                }
            }
            stored.next().is_none()
        });
        if unchanged {
            return;
        }
        let queried: HashSet<&Path> = urls
            .clone()
            .filter(|(p, url)| !bare(p, url))
            .map(|(p, _)| p)
            .collect();
        let named = urls
            .filter(|(p, _)| queried.contains(p))
            .map(|(p, url)| (p.to_path_buf(), url.to_string()))
            .collect();
        self.ensure_module(path).import_urls = named;
    }

    /// Record a module's imports, returning the dependencies it no longer
    /// imports that nothing else imports either (Vite's `prunedImports` in
    /// `updateModuleInfo`): the client is told to prune them so their side
    /// effects (an injected stylesheet) are undone.
    pub fn set_imports<P: AsRef<Path>>(&mut self, importer: &Path, imports: &[P]) -> Vec<PathBuf> {
        let listed = |old: &Path| imports.iter().any(|i| i.as_ref() == old);
        // Every warm request re-registers the same imports: return without
        // allocating (tests/warm_path.rs). `imports` may repeat a path, so the
        // comparison is set-shaped; barrel-sized lists use one borrowed set
        // instead of the O(n*m) double scan.
        const SCAN_LIMIT: usize = 32;
        let unchanged = self.modules.get(importer).is_some_and(|node| {
            if imports.len() <= SCAN_LIMIT && node.imports.len() <= SCAN_LIMIT {
                imports.iter().all(|i| node.imports.contains(i.as_ref()))
                    && node.imports.iter().all(|old| listed(old))
            } else {
                let mut distinct: std::collections::HashSet<&Path> =
                    std::collections::HashSet::with_capacity(imports.len());
                for i in imports {
                    let p = i.as_ref();
                    if !node.imports.contains(p) {
                        return false;
                    }
                    distinct.insert(p);
                }
                distinct.len() == node.imports.len()
            }
        });
        if unchanged {
            return Vec::new();
        }
        // The dropped imports come out of the set as they are, not copied;
        // each then takes this importer off the module it names.
        let stale: Vec<PathBuf> = self
            .ensure_module(importer)
            .imports
            .extract_if(|old| !listed(old))
            .collect();
        let mut pruned = Vec::new();
        for old in stale {
            if let Some(node) = self.modules.get_mut(&old) {
                node.importers.remove(importer);
                if node.importers.is_empty() {
                    pruned.push(old);
                }
            }
        }
        for import in imports {
            self.add_import(importer, import.as_ref());
        }
        pruned.sort();
        pruned
    }

    /// Stamp pruned modules so a later re-import fetches and re-runs them
    /// (their side effects were undone), as Vite's `handlePrunedModules`.
    pub fn stamp_pruned(&mut self, paths: &[PathBuf], timestamp: u64) {
        self.stamp_all(paths, timestamp);
    }

    /// A new HMR timestamp on `paths`, which re-arms their invalidation.
    fn stamp_all(&mut self, paths: &[PathBuf], timestamp: u64) {
        for path in paths {
            if let Some(node) = self.modules.get_mut(path) {
                node.last_hmr_timestamp = timestamp;
                node.last_hmr_invalidation_received = false;
            }
        }
    }

    /// Accept a client's `import.meta.hot.invalidate()` for `changed`: only a
    /// self-accepting module an update already touched, and only once per
    /// update (Vite's `lastHMRInvalidationReceived`). Its importers (see
    /// [`ModuleGraph::dirty_closure`]) are stamped with the module's own
    /// stamp, the timestamp of the update that touched it: Vite's handler
    /// calls `updateModules(env, file, [...mod.importers],
    /// mod.lastHMRTimestamp, firstInvalidatedBy)`, so the importers' update is
    /// part of that same update, not a newer one. The module itself is left
    /// as it is, so the instance the browser already loaded is reused rather
    /// than re-evaluated. Returns that timestamp and the stamped importers, or
    /// `None` when the call is ignored.
    pub fn accept_invalidation(&mut self, changed: &Path) -> Option<(u64, Vec<PathBuf>)> {
        let node = self.modules.get_mut(changed)?;
        if !node.is_self_accepting
            || node.last_hmr_timestamp == 0
            || node.last_hmr_invalidation_received
        {
            return None;
        }
        node.last_hmr_invalidation_received = true;
        let timestamp = node.last_hmr_timestamp;
        // Every importer is a module of the update, one that accepts
        // `changed` as a dep included: Vite passes `[...mod.importers]`
        // (self-imports left out) to `updateModules`, which invalidates each
        // and walks up from it.
        let node = &self.modules[changed];
        let mut dirty: Vec<PathBuf> = node
            .importers
            .iter()
            .filter(|p| p.as_path() != changed)
            .flat_map(|importer| self.dirty_closure(importer))
            .filter(|p| p != changed)
            .collect();
        dirty.sort();
        dirty.dedup();
        self.stamp_all(&dirty, timestamp);
        Some((timestamp, dirty))
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.modules.contains_key(path)
    }

    pub fn module_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.modules.keys().cloned().collect();
        paths.sort();
        paths
    }

    pub fn node(&self, path: &Path) -> Option<&ModuleNode> {
        self.modules.get(path)
    }

    /// Record an HMR update of `changed`: stamp it and every module it dirties
    /// (its importers, through the accepting boundaries and above them, see
    /// [`ModuleGraph::dirty_closure`]) with `timestamp`, and return that dirty
    /// set. Mirrors Vite's `moduleGraph.invalidateModule` walking importers.
    pub fn stamp_update(&mut self, changed: &Path, timestamp: u64) -> Vec<PathBuf> {
        let dirty = self.dirty_closure(changed);
        self.stamp_all(&dirty, timestamp);
        dirty
    }

    /// Vite's `moduleGraph.onFileChange`, run on every change whether HMR is
    /// on or not: the changed module is hard-invalidated, then each importer
    /// that does not accept it is invalidated in turn. An importer for which
    /// `soft` holds (Vite: a JS importer) is soft-invalidated, only its import
    /// timestamps to refresh, which takes no work here; any other (a
    /// stylesheet, whose output inlines its deps) is hard-invalidated, even
    /// when reached through a soft one. Returns the hard-invalidated modules.
    pub fn invalidate_on_change(
        &mut self,
        changed: &Path,
        soft: impl Fn(&Path) -> bool,
    ) -> Vec<PathBuf> {
        if !self.modules.contains_key(changed) {
            return Vec::new();
        }
        self.invalidation_stamp += 1;
        let stamp = self.invalidation_stamp;
        // The walk reads the graph and names its modules by the graph's own
        // paths; the stamping, which the walk never reads, follows it.
        let mut hard: Vec<&Path> = Vec::new();
        let mut seen_hard: HashSet<&Path> = HashSet::new();
        let mut seen_soft: HashSet<&Path> = HashSet::new();
        let mut stack: Vec<(&Path, bool)> = vec![(changed, false)];
        while let Some((path, is_soft)) = stack.pop() {
            // Vite's `seen` check: a module is revisited only to move it from
            // soft to hard.
            if seen_hard.contains(path) || (is_soft && !seen_soft.insert(path)) {
                continue;
            }
            let Some((path, node)) = self.modules.get_key_value(path) else {
                continue;
            };
            let path = path.as_path();
            if !is_soft {
                seen_hard.insert(path);
                hard.push(path);
            }
            for importer in &node.importers {
                let importer = importer.as_path();
                let accepts = self
                    .modules
                    .get(importer)
                    .is_some_and(|n| n.accepted_hmr_deps.contains(path));
                if !accepts {
                    let importer_soft = soft(importer);
                    stack.push((importer, importer_soft));
                }
            }
        }
        let hard: Vec<PathBuf> = hard.into_iter().map(Path::to_path_buf).collect();
        for path in &hard {
            if let Some(node) = self.modules.get_mut(path) {
                node.last_invalidation_timestamp = stamp;
            }
        }
        hard
    }

    pub fn invalidation_timestamp(&self, path: &Path) -> u64 {
        self.modules
            .get(path)
            .map(|n| n.last_invalidation_timestamp)
            .unwrap_or(0)
    }

    pub fn hmr_timestamp(&self, path: &Path) -> u64 {
        self.modules
            .get(path)
            .map(|n| n.last_hmr_timestamp)
            .unwrap_or(0)
    }

    /// The newest HMR timestamp among a module's direct imports: part of the
    /// module's compile cache key, so a cached importer is recompiled (and its
    /// import specifiers re-stamped) after one of its imports updates.
    pub fn imports_timestamp(&self, path: &Path) -> u64 {
        self.modules
            .get(path)
            .map(|n| {
                n.imports
                    .iter()
                    .map(|i| self.hmr_timestamp(i))
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_change_hard_invalidates_the_stylesheets_that_inline_it() {
        // main.tsx -> app.css -> theme.css; Button.tsx -> app.css (a scanned
        // source); App.tsx -> Button.tsx, and App accepts Button.
        let mut g = ModuleGraph::new();
        let p = Path::new;
        g.add_import(p("/src/main.tsx"), p("/src/app.css"));
        g.add_import(p("/src/app.css"), p("/src/theme.css"));
        g.add_import(p("/src/app.css"), p("/src/Button.tsx"));
        g.add_import(p("/src/App.tsx"), p("/src/Button.tsx"));
        g.set_accepted_deps(p("/src/App.tsx"), &[PathBuf::from("/src/Button.tsx")]);
        let soft = |m: &Path| !m.to_string_lossy().ends_with(".css");

        let mut hard = g.invalidate_on_change(p("/src/theme.css"), soft);
        hard.sort();
        assert_eq!(
            hard,
            vec![
                PathBuf::from("/src/app.css"),
                PathBuf::from("/src/theme.css")
            ]
        );
        let first = g.invalidation_timestamp(p("/src/app.css"));
        assert!(first > 0);
        assert_eq!(
            g.invalidation_timestamp(p("/src/main.tsx")),
            0,
            "a JS importer is soft"
        );

        let mut hard = g.invalidate_on_change(p("/src/Button.tsx"), soft);
        hard.sort();
        assert_eq!(
            hard,
            vec![
                PathBuf::from("/src/Button.tsx"),
                PathBuf::from("/src/app.css")
            ]
        );
        assert!(
            g.invalidation_timestamp(p("/src/app.css")) > first,
            "stamps only grow"
        );
        assert_eq!(
            g.invalidation_timestamp(p("/src/App.tsx")),
            0,
            "accepting importer untouched"
        );

        assert!(g
            .invalidate_on_change(p("/src/unknown.css"), soft)
            .is_empty());
    }

    #[test]
    fn stamp_update_marks_the_chain_through_the_boundary() {
        // main -> App (boundary) -> hooks -> utils; Page -> hooks too, and
        // Page accepts hooks itself.
        let mut g = ModuleGraph::new();
        let (main, app, hooks, utils, page) = (
            Path::new("/src/main.tsx"),
            Path::new("/src/App.tsx"),
            Path::new("/src/hooks.ts"),
            Path::new("/src/utils.ts"),
            Path::new("/src/Page.tsx"),
        );
        g.add_import(main, app);
        g.add_import(app, hooks);
        g.add_import(hooks, utils);
        g.add_import(page, hooks);
        g.set_self_accepting(app, true);
        g.set_accepted_deps(page, &[hooks.to_path_buf()]);

        let mut dirty = g.stamp_update(utils, 7);
        dirty.sort();
        assert_eq!(
            dirty,
            vec![
                app.to_path_buf(),
                hooks.to_path_buf(),
                main.to_path_buf(),
                utils.to_path_buf()
            ]
        );
        assert_eq!(g.hmr_timestamp(utils), 7);
        assert_eq!(g.hmr_timestamp(hooks), 7);
        assert_eq!(
            g.hmr_timestamp(app),
            7,
            "the boundary is re-fetched, so it is stamped"
        );
        // Not re-fetched by this update, but its compiled output names App
        // by url: as Vite's invalidateModule walks past a self-accepting
        // importer, it is stamped (and recompiled) so it names App under the
        // same `?t=` as any importer compiled after the update.
        assert_eq!(
            g.hmr_timestamp(main),
            7,
            "above the boundary is stamped too"
        );
        assert_eq!(
            g.hmr_timestamp(page),
            0,
            "an importer that accepts the dep itself is not (acceptedHmrDeps)"
        );
        assert_eq!(g.hmr_timestamp(Path::new("/nope.ts")), 0);
    }

    #[test]
    fn imports_timestamp_is_the_newest_direct_import_stamp() {
        let mut g = ModuleGraph::new();
        let (app, a, b) = (
            Path::new("/App.tsx"),
            Path::new("/a.ts"),
            Path::new("/b.ts"),
        );
        g.add_import(app, a);
        g.add_import(app, b);
        g.set_self_accepting(app, true);
        assert_eq!(g.imports_timestamp(app), 0);
        g.stamp_update(a, 3);
        g.stamp_update(b, 9);
        assert_eq!(g.imports_timestamp(app), 9);
        // A later update of `a` moves the key again even though `b` is newer than 3 was.
        g.stamp_update(a, 12);
        assert_eq!(g.imports_timestamp(app), 12);
        assert_eq!(g.imports_timestamp(a), 0, "leaf has no imports");
    }

    // Vite's partial accept (acceptExports + importedBindings): the module is
    // its own boundary, an importer whose used bindings are all listed is
    // gated, and any other importer propagates (to a reload at an entry).
    #[test]
    fn accept_exports_gates_on_the_importers_used_bindings() {
        let (main, mod_) = (Path::new("/main.js"), Path::new("/mod.js"));
        let mut g = ModuleGraph::new();
        g.add_import(main, mod_);
        g.set_accepted_exports(mod_, Some(&["a".into()]));

        // Importer uses only the accepted export: the partial boundary covers it.
        g.set_imported_bindings(main, [(mod_, ["a".to_string()].as_slice())].into_iter());
        let targets = g.update_targets(mod_).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].boundary, mod_);

        // An unlisted binding, a namespace import and a missing bindings record
        // all climb past the boundary; main is an entry, so: full reload.
        for used in [vec!["a".into(), "b".into()], vec!["*".to_string()]] {
            g.set_imported_bindings(main, [(mod_, used.as_slice())].into_iter());
            assert!(g.update_targets(mod_).is_err(), "must propagate past mod");
        }
        g.set_imported_bindings(main, std::iter::empty::<(&Path, &[String])>());
        assert!(
            g.update_targets(mod_).is_err(),
            "unknown bindings propagate"
        );

        // A side-effect import (analyzed, zero names) is within any accepted set.
        g.set_imported_bindings(main, [(mod_, [].as_slice())].into_iter());
        let targets = g.update_targets(mod_).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].boundary, mod_);

        // A partially accepting module with no importers is not a dead end.
        let lone = Path::new("/lone.js");
        g.ensure_module(lone);
        g.set_accepted_exports(lone, Some(&["x".into()]));
        let targets = g.update_targets(lone).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].boundary, lone);
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn graph() -> ModuleGraph {
        let mut g = ModuleGraph::new();
        g.add_import(&p("main.tsx"), &p("App.tsx"));
        g.add_import(&p("App.tsx"), &p("Button.tsx"));
        g.set_self_accepting(&p("App.tsx"), true);
        g.set_self_accepting(&p("Button.tsx"), true);
        g
    }

    #[test]
    fn change_to_self_accepting_leaf_updates_in_place() {
        let decision = graph().propagate_update(&p("Button.tsx"));
        assert_eq!(
            decision,
            HmrDecision::Update {
                boundaries: vec![p("Button.tsx")]
            }
        );
    }

    #[test]
    fn change_propagates_up_to_nearest_boundary() {
        let mut g = graph();
        g.add_import(&p("Button.tsx"), &p("utils.ts"));
        let decision = g.propagate_update(&p("utils.ts"));
        assert_eq!(
            decision,
            HmrDecision::Update {
                boundaries: vec![p("Button.tsx")]
            }
        );
    }

    #[test]
    fn propagate_from_seeds_matches_single_seed_propagation() {
        let mut g = graph();
        g.add_import(&p("Button.tsx"), &p("utils.ts"));
        let seed = p("utils.ts");
        let via_seeds = g.propagate_from_seeds(&[seed.as_path()]);
        assert_eq!(
            via_seeds,
            HmrDecision::Update {
                boundaries: vec![p("Button.tsx")]
            }
        );
    }

    #[test]
    fn propagate_from_seeds_dedupes_shared_boundaries() {
        let mut g = graph();
        g.add_import(&p("Button.tsx"), &p("a.ts"));
        g.add_import(&p("Button.tsx"), &p("b.ts"));
        let a = p("a.ts");
        let b = p("b.ts");
        let decision = g.propagate_from_seeds(&[a.as_path(), b.as_path()]);
        assert_eq!(
            decision,
            HmrDecision::Update {
                boundaries: vec![p("Button.tsx")]
            }
        );
    }

    #[test]
    fn propagate_from_seeds_unknown_seed_forces_full_reload() {
        let g = graph();
        let missing = p("does-not-exist.ts");
        assert!(matches!(
            g.propagate_from_seeds(&[missing.as_path()]),
            HmrDecision::FullReload { .. }
        ));
    }

    #[test]
    fn node_returns_known_modules_only() {
        let g = graph();
        assert!(g.node(&p("App.tsx")).is_some());
        assert!(g.node(&p("never-seen.ts")).is_none());
    }

    #[test]
    fn dead_end_at_entry_forces_full_reload() {
        let mut g = graph();
        g.set_self_accepting(&p("App.tsx"), false);
        g.add_import(&p("App.tsx"), &p("config.ts"));
        assert!(matches!(
            g.propagate_update(&p("config.ts")),
            HmrDecision::FullReload { .. }
        ));
    }

    #[test]
    fn unknown_module_forces_full_reload() {
        assert!(matches!(
            graph().propagate_update(&p("never-imported.ts")),
            HmrDecision::FullReload { .. }
        ));
    }

    #[test]
    fn invalidate_skips_own_acceptance_and_climbs_to_importer() {
        let targets = graph()
            .update_targets_from_importers(&p("Button.tsx"))
            .unwrap();
        assert_eq!(
            targets
                .iter()
                .map(|t| t.boundary.clone())
                .collect::<Vec<_>>(),
            vec![p("App.tsx")]
        );
        assert!(graph()
            .update_targets_from_importers(&p("App.tsx"))
            .is_err());
    }

    #[test]
    fn set_imports_drops_stale_reverse_edges() {
        let mut g = graph();
        g.add_import(&p("App.tsx"), &p("old-dep.ts"));
        g.set_imports(&p("App.tsx"), &[p("Button.tsx")]);
        assert!(matches!(
            g.propagate_update(&p("old-dep.ts")),
            HmrDecision::FullReload { .. }
        ));
        assert_eq!(
            g.propagate_update(&p("Button.tsx")),
            HmrDecision::Update {
                boundaries: vec![p("Button.tsx")]
            }
        );
    }

    #[test]
    fn diamond_graphs_dedupe_boundaries() {
        let mut g = ModuleGraph::new();
        for parent in ["A.tsx", "B.tsx"] {
            g.add_import(&p("main.tsx"), &p(parent));
            g.add_import(&p(parent), &p("shared.ts"));
            g.set_self_accepting(&p(parent), true);
        }
        let decision = g.propagate_update(&p("shared.ts"));
        assert_eq!(
            decision,
            HmrDecision::Update {
                boundaries: vec![p("A.tsx"), p("B.tsx")]
            }
        );
        // The entry above both boundaries is stamped too (Vite's
        // invalidateModule walks past them), once.
        assert_eq!(
            g.stamp_update(&p("shared.ts"), 1),
            vec![p("A.tsx"), p("B.tsx"), p("main.tsx"), p("shared.ts")]
        );
    }

    #[test]
    fn diamond_ladder_is_linear_not_exponential() {
        let n = 60;
        let mut g = ModuleGraph::new();
        let m = |i: usize| p(&format!("M{i}.ts"));
        for i in 0..n {
            for side in ["A", "B"] {
                let mid = p(&format!("{side}{i}.ts"));
                g.add_import(&mid, &m(i));
                g.add_import(&m(i + 1), &mid);
            }
        }
        g.add_import(&p("Root.tsx"), &m(n));
        g.set_self_accepting(&p("Root.tsx"), true);

        assert_eq!(
            g.propagate_update(&m(0)),
            HmrDecision::Update {
                boundaries: vec![p("Root.tsx")]
            }
        );
    }

    #[test]
    fn import_cycles_do_not_hang_propagation() {
        // A pure cycle with no entry and no boundary: nothing is loaded from it,
        // so, like Vite, there is nothing to update and nothing to reload.
        let mut g = ModuleGraph::new();
        g.add_import(&p("a.ts"), &p("b.ts"));
        g.add_import(&p("b.ts"), &p("a.ts"));
        assert_eq!(
            g.propagate_update(&p("a.ts")),
            HmrDecision::Update { boundaries: vec![] }
        );
    }

    #[test]
    fn dep_accepting_importer_is_the_boundary_for_that_dep() {
        // main -> util ; main declares hot.accept(['/util.ts'], cb) but is not self-accepting.
        let mut g = ModuleGraph::new();
        g.add_import(&p("main.ts"), &p("util.ts"));
        g.set_accepted_deps(&p("main.ts"), &[p("util.ts")]);
        assert_eq!(
            g.update_targets(&p("util.ts")).unwrap(),
            vec![target("main.ts", "util.ts", false)]
        );
        assert_eq!(
            g.propagate_update(&p("util.ts")),
            HmrDecision::Update {
                boundaries: vec![p("main.ts")]
            }
        );
        // The importer is not re-fetched, so it is not dirty.
        assert_eq!(g.stamp_update(&p("util.ts"), 1), vec![p("util.ts")]);
        // Editing main itself still reaches the entry with no boundary.
        assert!(matches!(
            g.propagate_update(&p("main.ts")),
            HmrDecision::FullReload { .. }
        ));
        // A self-accepting module reports itself as acceptedPath.
        g.set_self_accepting(&p("main.ts"), true);
        assert_eq!(
            g.update_targets(&p("main.ts")).unwrap(),
            vec![target("main.ts", "main.ts", false)]
        );
    }

    fn target(boundary: &str, accepted: &str, within_circular_import: bool) -> UpdateTarget {
        UpdateTarget {
            boundary: p(boundary),
            accepted: p(accepted),
            within_circular_import,
        }
    }

    #[test]
    fn boundary_inside_an_import_cycle_is_flagged() {
        // main -> A (boundary) -> b -> A : b's update stops at A, which b also
        // imports, so a failed re-import of A must reset the page.
        let mut g = ModuleGraph::new();
        g.add_import(&p("main.ts"), &p("A.tsx"));
        g.add_import(&p("A.tsx"), &p("b.ts"));
        g.add_import(&p("b.ts"), &p("A.tsx"));
        g.set_self_accepting(&p("A.tsx"), true);
        assert_eq!(
            g.update_targets(&p("b.ts")).unwrap(),
            vec![target("A.tsx", "A.tsx", true)]
        );
        // A cycle that does not involve the boundary is not flagged.
        let mut g = ModuleGraph::new();
        g.add_import(&p("main.ts"), &p("A.tsx"));
        g.add_import(&p("A.tsx"), &p("b.ts"));
        g.add_import(&p("b.ts"), &p("c.ts"));
        g.add_import(&p("c.ts"), &p("b.ts"));
        g.set_self_accepting(&p("A.tsx"), true);
        assert_eq!(
            g.update_targets(&p("c.ts")).unwrap(),
            vec![target("A.tsx", "A.tsx", false)]
        );
        // A dep-accepting boundary that the changed module imports back.
        let mut g = ModuleGraph::new();
        g.add_import(&p("main.ts"), &p("store.ts"));
        g.add_import(&p("store.ts"), &p("util.ts"));
        g.add_import(&p("util.ts"), &p("main.ts"));
        g.set_accepted_deps(&p("main.ts"), &[p("store.ts")]);
        assert_eq!(
            g.update_targets(&p("util.ts")).unwrap(),
            vec![target("main.ts", "store.ts", true)]
        );
        // A cycle below the accepted dependency, not involving the boundary.
        let mut g = ModuleGraph::new();
        g.add_import(&p("main.ts"), &p("store.ts"));
        g.add_import(&p("store.ts"), &p("util.ts"));
        g.add_import(&p("util.ts"), &p("store.ts"));
        g.set_accepted_deps(&p("main.ts"), &[p("store.ts")]);
        assert_eq!(
            g.update_targets(&p("util.ts")).unwrap(),
            vec![target("main.ts", "store.ts", false)]
        );
    }

    #[test]
    fn set_imports_with_the_same_set_changes_nothing() {
        let mut g = ModuleGraph::new();
        g.set_imports(&p("App.tsx"), &[p("a.ts"), p("b.ts")]);
        g.set_imports(&p("main.tsx"), &[p("a.ts")]);
        // Order and repeats do not matter; the list may be borrowed paths.
        for same in [
            vec![p("b.ts"), p("a.ts")],
            vec![p("a.ts"), p("a.ts"), p("b.ts")],
            // Path equality is component-wise, as the keys are: a trailing
            // separator is the same path.
            vec![p("a.ts/"), p("b.ts")],
        ] {
            assert_eq!(g.set_imports(&p("App.tsx"), &same), Vec::<PathBuf>::new());
            let borrowed: Vec<&Path> = same.iter().map(PathBuf::as_path).collect();
            assert_eq!(
                g.set_imports(&p("App.tsx"), &borrowed),
                Vec::<PathBuf>::new()
            );
        }
        assert_eq!(
            g.node(&p("App.tsx")).unwrap().imports,
            [p("a.ts"), p("b.ts")].into_iter().collect()
        );
        assert_eq!(
            g.node(&p("a.ts")).unwrap().importers,
            [p("App.tsx"), p("main.tsx")].into_iter().collect()
        );
        assert_eq!(
            g.node(&p("b.ts")).unwrap().importers,
            [p("App.tsx")].into_iter().collect()
        );
        // A module with no imports stays that way; an unknown one is created.
        g.ensure_module(&p("leaf.ts"));
        assert_eq!(
            g.set_imports(&p("leaf.ts"), &Vec::<PathBuf>::new()),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            g.set_imports(&p("new.ts"), &Vec::<PathBuf>::new()),
            Vec::<PathBuf>::new()
        );
        assert!(g.contains(&p("new.ts")));
    }

    #[test]
    fn a_repeated_import_still_prunes_the_dropped_one() {
        // `./a.css` and `./a.css?inline` both key a.css, so a module's import
        // list can repeat a path: [a, a] must not pass for {a, b}, and a
        // leading `./` is not the same path as none.
        let mut g = ModuleGraph::new();
        g.set_imports(&p("App.tsx"), &[p("a.css"), p("b.ts")]);
        assert_eq!(
            g.set_imports(&p("App.tsx"), &[p("a.css"), p("a.css")]),
            vec![p("b.ts")]
        );
        assert!(g.node(&p("b.ts")).unwrap().importers.is_empty());
        assert_eq!(
            g.node(&p("App.tsx")).unwrap().imports,
            [p("a.css")].into_iter().collect()
        );
        assert_eq!(
            g.set_imports(&p("App.tsx"), &[p("./a.css")]),
            vec![p("a.css")]
        );
        assert_eq!(
            g.node(&p("App.tsx")).unwrap().imports,
            [p("./a.css")].into_iter().collect()
        );
    }

    #[test]
    fn set_imports_reports_pruned_dependencies() {
        let mut g = graph();
        g.add_import(&p("App.tsx"), &p("a.css"));
        g.add_import(&p("main.tsx"), &p("shared.ts"));
        g.add_import(&p("App.tsx"), &p("shared.ts"));
        // App drops a.css (nothing else imports it) and shared.ts (main still does).
        assert_eq!(
            g.set_imports(&p("App.tsx"), &[p("Button.tsx")]),
            vec![p("a.css")]
        );
        assert!(g
            .node(&p("shared.ts"))
            .unwrap()
            .importers
            .contains(&p("main.tsx")));
        // Re-adding the import yields no prune and the pruned stamp makes a re-import fetch anew.
        g.stamp_pruned(&[p("a.css")], 42);
        assert_eq!(g.hmr_timestamp(&p("a.css")), 42);
        assert_eq!(
            g.set_imports(&p("App.tsx"), &[p("Button.tsx"), p("a.css")]),
            Vec::<PathBuf>::new()
        );
        // Untouched imports never prune.
        assert_eq!(
            g.set_imports(&p("App.tsx"), &[p("Button.tsx"), p("a.css")]),
            Vec::<PathBuf>::new()
        );
    }

    /// Vite's `vite:invalidate` handler passes `[...mod.importers]` to
    /// `updateModules`, which invalidates each one whether or not it accepts
    /// the invalidated module as a dep (that filter is on the walk up from a
    /// module, not on the update's own modules).
    #[test]
    fn an_invalidation_stamps_an_importer_that_accepts_the_module_as_a_dep() {
        // main -> Page -> Widget (self-accepting); Page accepts Widget.
        let mut g = ModuleGraph::new();
        let (main, page, widget) = (p("main.tsx"), p("Page.tsx"), p("Widget.tsx"));
        g.add_import(&main, &page);
        g.add_import(&page, &widget);
        g.set_self_accepting(&widget, true);
        g.set_accepted_deps(&page, std::slice::from_ref(&widget));

        // An edit of Widget stops at Page, which takes the new module itself.
        assert_eq!(g.stamp_update(&widget, 3), vec![widget.clone()]);
        assert_eq!(g.hmr_timestamp(&page), 0);

        assert_eq!(
            g.accept_invalidation(&widget),
            Some((3, vec![page.clone(), main.clone()]))
        );
        assert_eq!(g.hmr_timestamp(&page), 3, "the accepting importer");
        assert_eq!(g.hmr_timestamp(&main), 3, "and what imports it");
        assert_eq!(g.hmr_timestamp(&widget), 3, "the module keeps its stamp");
    }

    #[test]
    fn invalidation_is_accepted_once_per_update_and_stamps_importers_only() {
        // main -> App (boundary) -> Button (boundary)
        let mut g = graph();
        // Never updated: Vite ignores the invalidate.
        assert_eq!(g.accept_invalidation(&p("Button.tsx")), None);
        g.stamp_update(&p("Button.tsx"), 3);
        // The importers' update is the same update: Vite hands
        // `mod.lastHMRTimestamp` to updateModules, not a new time.
        assert_eq!(
            g.accept_invalidation(&p("Button.tsx")),
            Some((3, vec![p("App.tsx"), p("main.tsx")]))
        );
        assert_eq!(
            g.hmr_timestamp(&p("App.tsx")),
            3,
            "the importer carries the module's stamp"
        );
        assert_eq!(
            g.hmr_timestamp(&p("main.tsx")),
            3,
            "and the importer's importer, as Vite's updateModules invalidates them"
        );
        assert_eq!(
            g.hmr_timestamp(&p("Button.tsx")),
            3,
            "the invalidated module keeps its stamp"
        );
        assert_eq!(
            g.accept_invalidation(&p("Button.tsx")),
            None,
            "second call for the same update"
        );
        g.stamp_update(&p("Button.tsx"), 7);
        assert_eq!(
            g.accept_invalidation(&p("Button.tsx")).map(|(t, _)| t),
            Some(7),
            "a new update re-arms it, under that update's stamp"
        );
        // Not self-accepting: ignored.
        g.add_import(&p("Button.tsx"), &p("util.ts"));
        g.stamp_update(&p("util.ts"), 9);
        assert_eq!(g.accept_invalidation(&p("util.ts")), None);
        assert_eq!(
            g.update_targets_from_importers(&p("Button.tsx")).unwrap(),
            vec![target("App.tsx", "App.tsx", false)]
        );
        assert!(
            g.update_targets_from_importers(&p("main.tsx")).is_err(),
            "an entry reloads"
        );
    }

    #[test]
    fn a_cycle_on_the_way_to_a_boundary_does_not_force_a_reload() {
        // App (boundary) -> a <-> b ; editing b must hot-update App.
        let mut g = ModuleGraph::new();
        g.add_import(&p("App.tsx"), &p("a.ts"));
        g.add_import(&p("a.ts"), &p("b.ts"));
        g.add_import(&p("b.ts"), &p("a.ts"));
        g.set_self_accepting(&p("App.tsx"), true);
        assert_eq!(
            g.propagate_update(&p("b.ts")),
            HmrDecision::Update {
                boundaries: vec![p("App.tsx")]
            }
        );
        // ...but a cycle whose other importer path reaches an entry still reloads.
        g.add_import(&p("main.ts"), &p("b.ts"));
        assert!(matches!(
            g.propagate_update(&p("b.ts")),
            HmrDecision::FullReload { .. }
        ));
    }
}
