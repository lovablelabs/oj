// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! How the app's Vite applies tsconfig `paths`. vite-tsconfig-paths answers
//! for itself: oj's plugin host runs it ahead of oj's resolver wherever Vite
//! runs it (dev, SSR, the dep scan, the Start client, builds and plugins'
//! `this.resolve`), with its own options, `skip` and `importerFilter`;
//! where no host runs it, oj stands in for it under its defaults
//! ([`StandIn`]).
//! Vite's own resolver (`resolve.tsconfigPaths`) is oxc's, which oj's
//! resolver runs per importer as Vite does.

/// How the app's Vite applies tsconfig `paths`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TsconfigPaths {
    /// vite-tsconfig-paths runs: in the plugin host, ahead of oj's
    /// resolver, with its own options, so oj applies no `paths` itself (what
    /// reaches oj the plugin passed on to vite:resolve).
    Plugin,
    /// vite-tsconfig-paths as the config lists it, with no plugin host to
    /// run it: oj stands in for the plugin ([`StandIn`]) where Vite runs
    /// it, and applies no `paths` to what the plugin passes on.
    PluginStandIn,
    /// vite-tsconfig-paths and `resolve.tsconfigPaths: true`: the plugin
    /// first, Vite's own resolver for whatever it passes on.
    PluginNative,
    /// `resolve.tsconfigPaths: true`: Vite 8's own resolver (oxc, the
    /// tsconfig that owns the importer), an exact key first, a declaration
    /// file served like any file.
    Native,
    /// Neither (or the plugins are unknown): Vite's dev server applies no
    /// `paths`. `vite build` lets rolldown's own resolver apply them to what
    /// its resolve plugin leaves (`TsconfigAnswer::Bundler` for a build).
    #[default]
    Neither,
    /// No `paths` at all (Vite's module runner resolving an external).
    Off,
}

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use oxc_resolver::{Resolver, TsConfig};

/// oj standing in for vite-tsconfig-paths ([`TsconfigPaths::PluginStandIn`]):
/// the plugin's resolution (6.1.1 under its defaults) over the tsconfigs
/// oxc parses. A directory's projects are its `tsconfig.json` and
/// `jsconfig.json` with their project references, in file name order; an
/// importer's are its directory's, then each parent's up to the file
/// system root (`node_modules` and `.git` directories skipped), the
/// plugin's lazy discovery. A project applies to an importer by its
/// extension (TypeScript's; any module's under `allowJs` or a jsconfig)
/// and by the project's `include`, `exclude` and `outDir`. It maps a bare
/// specifier through its `paths` in the plugin's order (the longest text
/// ahead of the `*` first, keys without one last, written order between
/// equals), each target resolved as Vite resolves a path, and failing
/// those through `baseUrl`. A declaration file is no answer (the next
/// project's turn); a project that applies and maps nothing ends the
/// search, as the plugin's `notFound` does, and the specifier goes on as
/// the plugin passes it on.
#[derive(Default)]
pub(crate) struct StandIn {
    /// Each importer directory's projects, in the order they are tried.
    projects: Mutex<HashMap<PathBuf, Arc<Vec<Arc<Project>>>>>,
}

impl StandIn {
    pub(crate) fn clear(&self) {
        self.projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// The file `specifier` maps to for `importer`, resolved by `resolve`
    /// (Vite's resolution of a path), or None: the specifier goes on as
    /// written.
    pub(crate) fn map(
        &self,
        tsconfigs: &Resolver,
        importer: &Path,
        specifier: &str,
        resolve: &dyn Fn(&Path) -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        if specifier.starts_with('.') || specifier.starts_with('/') {
            return None;
        }
        let dir = importer.parent()?;
        for project in self.projects(tsconfigs, dir).iter() {
            match project.map(importer, specifier, resolve) {
                Mapped::File(file) => return Some(file),
                Mapped::NotFound => return None,
                Mapped::NotApplicable => {}
            }
        }
        None
    }

    fn projects(&self, tsconfigs: &Resolver, dir: &Path) -> Arc<Vec<Arc<Project>>> {
        let mut cache = self
            .projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(projects) = cache.get(dir) {
            return Arc::clone(projects);
        }
        let mut projects = Vec::new();
        for ancestor in dir.ancestors() {
            if ancestor.parent().is_none() {
                break;
            }
            if ancestor
                .file_name()
                .is_some_and(|name| name == "node_modules" || name == ".git")
            {
                continue;
            }
            let mut found: Vec<Arc<TsConfig>> = Vec::new();
            for name in ["tsconfig.json", "jsconfig.json"] {
                let file = ancestor.join(name);
                if !file.is_file() {
                    continue;
                }
                let Ok(tsconfig) = tsconfigs.resolve_tsconfig(&file) else {
                    continue;
                };
                for project in std::iter::once(&tsconfig).chain(&tsconfig.references_resolved) {
                    if !found.iter().any(|p| p.path == project.path) {
                        found.push(Arc::clone(project));
                    }
                }
            }
            found.sort_by(|a, b| a.path.cmp(&b.path));
            projects.extend(found.iter().filter_map(|t| Project::new(t)).map(Arc::new));
        }
        let projects = Arc::new(projects);
        cache.insert(dir.to_path_buf(), Arc::clone(&projects));
        projects
    }
}

enum Mapped {
    File(PathBuf),
    /// The project applies and maps nothing: the plugin's `notFound`.
    NotFound,
    /// Not this project's importer, or a declaration file.
    NotApplicable,
}

/// One tsconfig as the plugin resolves by it.
struct Project {
    dir: PathBuf,
    /// `allowJs`, or a jsconfig: the plugin maps for any module, not only
    /// a TypeScript one.
    any_module: bool,
    include: globset::GlobSet,
    exclude: globset::GlobSet,
    /// `paths` in the plugin's order.
    mappings: Vec<Mapping>,
    base_url: Option<PathBuf>,
}

/// One `paths` key: `prefix*suffix`, or the whole key when it has no `*`.
struct Mapping {
    prefix: String,
    suffix: Option<String>,
    /// The targets, absolute, a `*` standing for the matched text.
    targets: Vec<PathBuf>,
}

impl Project {
    /// None where the plugin keeps no resolver for the config: no file can
    /// match it, or it has neither `paths` nor `baseUrl`.
    fn new(tsconfig: &TsConfig) -> Option<Project> {
        let no_files = matches!(tsconfig.files.as_deref(), Some([]))
            && tsconfig
                .include
                .as_deref()
                .is_none_or(<[PathBuf]>::is_empty);
        if no_files {
            return None;
        }
        let options = &tsconfig.compiler_options;
        if options.paths.is_none() && options.base_url.is_none() {
            return None;
        }
        let dir = tsconfig.directory().to_path_buf();
        let mut mappings: Vec<Mapping> = options
            .paths
            .iter()
            .flat_map(|paths| paths.iter())
            .map(|(key, targets)| match key.split_once('*') {
                Some((prefix, suffix)) => Mapping {
                    prefix: prefix.to_string(),
                    suffix: Some(suffix.to_string()),
                    targets: targets.clone(),
                },
                None => Mapping {
                    prefix: key.clone(),
                    suffix: None,
                    targets: targets.clone(),
                },
            })
            .collect();
        // `getPrefixLength`: the text ahead of the `*`, none for a key
        // without one (`substr(0, -1)` is empty), longest first, the
        // written order kept between equals (a stable sort).
        mappings
            .sort_by_key(|m| std::cmp::Reverse(m.suffix.as_ref().map_or(0, |_| m.prefix.len())));
        let relative = |path: &PathBuf| -> String {
            path.strip_prefix(&dir)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        };
        let include: Vec<String> = match &tsconfig.include {
            Some(include) if !include.is_empty() => include.iter().map(relative).collect(),
            _ => vec!["**/*".to_string()],
        };
        let mut exclude: Vec<String> = match &tsconfig.exclude {
            Some(exclude) if !exclude.is_empty() => exclude.iter().map(relative).collect(),
            _ => ["**/node_modules", "**/bower_components", "**/jspm_packages"]
                .map(str::to_string)
                .to_vec(),
        };
        if let Some(out_dir) = &options.out_dir {
            exclude.push(relative(out_dir));
        }
        let any_module = options.allow_js == Some(true)
            || tsconfig
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("jsconfig."));
        Some(Project {
            any_module,
            include: globs(&include),
            exclude: globs(&exclude),
            mappings,
            base_url: options.base_url.clone(),
            dir,
        })
    }

    fn map(&self, importer: &Path, id: &str, resolve: &dyn Fn(&Path) -> Option<PathBuf>) -> Mapped {
        if !self.applies_to(importer) {
            return Mapped::NotApplicable;
        }
        let found = self
            .by_paths(id, resolve)
            .or_else(|| self.by_base_url(id, resolve));
        match found {
            Some(file) if is_declaration(&file) => Mapped::NotApplicable,
            Some(file) => Mapped::File(file),
            None => Mapped::NotFound,
        }
    }

    /// The plugin's importer filter (its extension) and the config's
    /// `include` and `exclude`, over the importer's path under the config.
    fn applies_to(&self, importer: &Path) -> bool {
        let name = importer.to_string_lossy();
        let typescript = [".ts", ".tsx", ".mts", ".cts"];
        let any = [
            ".js", ".jsx", ".mjs", ".cjs", ".astro", ".mdx", ".svelte", ".vue",
        ];
        let supported = typescript.iter().any(|ext| name.ends_with(ext))
            || (self.any_module && any.iter().any(|ext| name.ends_with(ext)));
        if !supported {
            return false;
        }
        let Ok(relative) = importer.strip_prefix(&self.dir) else {
            return false;
        };
        self.include.is_match(relative) && !self.exclude.is_match(relative)
    }

    fn by_paths(&self, id: &str, resolve: &dyn Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
        self.mappings.iter().find_map(|mapping| {
            let matched = match &mapping.suffix {
                None => (id == mapping.prefix).then_some(""),
                Some(suffix) => (id.len() > mapping.prefix.len() + suffix.len()
                    && id.starts_with(&mapping.prefix)
                    && id.ends_with(suffix.as_str()))
                .then(|| &id[mapping.prefix.len()..id.len() - suffix.len()]),
            }?;
            mapping.targets.iter().find_map(|target| {
                let candidate = target.to_string_lossy().replace('*', matched);
                resolve(Path::new(&candidate))
            })
        })
    }

    fn by_base_url(&self, id: &str, resolve: &dyn Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
        let base_url = self.base_url.as_ref()?;
        let file = resolve(&base_url.join(id))?;
        // A JSON file for a specifier that does not name one is left alone.
        let json = |s: &str| s.ends_with(".json");
        (!json(&file.to_string_lossy()) || json(id)).then_some(file)
    }
}

/// The plugin's glob set over `include` or `exclude` entries, relative to
/// the config's directory: a glob as written, a path as the directory
/// under it (and the file itself when it has an extension).
fn globs(entries: &[String]) -> globset::GlobSet {
    let mut set = globset::GlobSetBuilder::new();
    let mut add = |glob: &str| {
        if let Ok(glob) = globset::GlobBuilder::new(glob)
            .literal_separator(true)
            .build()
        {
            set.add(glob);
        }
    };
    for entry in entries {
        let entry = entry.trim_start_matches("./").trim_end_matches('/');
        if entry
            .rsplit('/')
            .next()
            .is_some_and(|last| last.contains('*'))
        {
            add(entry);
        } else {
            add(&format!("{entry}/**"));
            let name = entry.rsplit('/').next().unwrap_or(entry);
            if name.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && !ext.is_empty()
                    && ext.chars().all(|c| c.is_alphanumeric() || c == '_')
            }) {
                add(entry);
            }
        }
    }
    set.build().unwrap_or_else(|_| globset::GlobSet::empty())
}

fn is_declaration(file: &Path) -> bool {
    file.to_string_lossy().ends_with(".d.ts")
}
