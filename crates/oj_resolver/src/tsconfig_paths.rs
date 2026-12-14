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
    /// [`Self::PluginNative`] with no plugin host: oj stands in for the
    /// plugin first, Vite's own resolver takes whatever it passes on.
    PluginStandInNative,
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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use oxc_resolver::{ExtendsField, PathUtil, Resolver, TsConfig};

/// The config files the plugin discovers (its `configNames` default).
const CONFIG_NAMES: [&str; 2] = ["tsconfig.json", "jsconfig.json"];
/// TypeScript's template for the directory of the config being read.
const CONFIG_DIR: &str = "${configDir}";

/// oj standing in for vite-tsconfig-paths ([`TsconfigPaths::PluginStandIn`]):
/// the plugin's resolution (6.1.1 under its defaults) over the tsconfigs it
/// would read. Its projects are every `tsconfig.json` and `jsconfig.json`
/// under the workspace root (Vite's `searchForWorkspaceRoot`: the nearest
/// pnpm, lerna or `workspaces` marker at or above the root, else the
/// nearest package root), `node_modules` and `.git` trees skipped, or, with
/// the plugin's `projects` option, those files alone; each with the
/// projects it references, filed under its own directory. An importer
/// tries its directory's projects in `localeCompare` order of their names,
/// then each parent's up to the file system root, which the plugin's walk
/// does not visit (its `getResolvers` stops at `path.parse(importer).root`).
/// A project applies to an importer by its
/// extension (TypeScript's; any module's under `allowJs` or a jsconfig)
/// and by the project's `include`, `exclude` and `outDir`, globs over the
/// importer's path relative to the project's directory, an inherited entry
/// rebased onto it as tsconfck rebases it (a base in the parent directory's
/// `**/*` is `../**/*`, which no importer under the project matches: the
/// plugin's reading, not TypeScript's). It maps a bare specifier through
/// its `paths` in the plugin's order (the longest text ahead of the first
/// `*` first, keys without one last, written order between equals; every
/// `*` filled from the match), each target resolved as Vite resolves a
/// path, and failing those through `baseUrl` (anchored at the config that
/// writes it). A declaration file is no answer (the next project's turn);
/// a project that applies and maps nothing ends the search, as the
/// plugin's `notFound` does, and the specifier goes on as the plugin
/// passes it on.
pub(crate) struct StandIn {
    root: PathBuf,
    /// The plugin's `projects` option as written, each relative to the
    /// root; None discovers them.
    projects: Option<Vec<PathBuf>>,
    discovered: Mutex<Option<Arc<Discovered>>>,
}

impl StandIn {
    pub(crate) fn new(root: &Path, projects: Option<&[PathBuf]>) -> StandIn {
        StandIn {
            root: root.to_path_buf(),
            projects: projects.map(<[PathBuf]>::to_vec),
            discovered: Mutex::new(None),
        }
    }

    pub(crate) fn clear(&self) {
        *self
            .discovered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// The file `specifier` maps to for `importer`, resolved by `resolve`
    /// (Vite's resolution of a path), or None: the specifier goes on as
    /// written. `packages` resolves a config's `extends` of a package.
    pub(crate) fn map(
        &self,
        packages: &Resolver,
        importer: &Path,
        specifier: &str,
        resolve: &dyn Fn(&Path) -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        if is_relative(specifier) || specifier.starts_with('/') || specifier.contains('\0') {
            return None;
        }
        // The plugin's `queryPattern`: the query comes off for the mapping
        // and goes back on the file.
        let (id, query) = match specifier.find('?') {
            Some(at) if at + 1 < specifier.len() => specifier.split_at(at),
            _ => (specifier, ""),
        };
        let dir = importer.parent()?;
        let discovered = self.discovered(packages);
        for ancestor in dir.ancestors() {
            // The plugin stops short of the file system root.
            if ancestor.parent().is_none() {
                break;
            }
            let Some(projects) = discovered.by_dir.get(ancestor) else {
                continue;
            };
            for project in projects {
                match project.map(importer, id, resolve) {
                    Mapped::File(file) if query.is_empty() => return Some(file),
                    Mapped::File(file) => {
                        return Some(PathBuf::from(format!("{}{query}", file.display())))
                    }
                    Mapped::NotFound => return None,
                    Mapped::NotApplicable => {}
                }
            }
        }
        None
    }

    fn discovered(&self, packages: &Resolver) -> Arc<Discovered> {
        let mut cache = self
            .discovered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(discovered) = &*cache {
            return Arc::clone(discovered);
        }
        let discovered = Arc::new(Discovered::load(
            &self.root,
            self.projects.as_deref(),
            packages,
        ));
        *cache = Some(Arc::clone(&discovered));
        discovered
    }
}

/// The plugin's projects, as its eager discovery files them.
#[derive(Default)]
struct Discovered {
    /// Each directory's projects, in the plugin's `sortProjects` order
    /// (`localeCompare` on the file names).
    by_dir: HashMap<PathBuf, Vec<Arc<Project>>>,
}

impl Discovered {
    fn load(root: &Path, projects: Option<&[PathBuf]>, packages: &Resolver) -> Discovered {
        let files: Vec<PathBuf> = match projects {
            // The option's entries, resolved against the root; a directory
            // names its tsconfig.json.
            Some(projects) => projects
                .iter()
                .map(|project| {
                    let file = if ends_with_json(project) {
                        project.clone()
                    } else {
                        project.join("tsconfig.json")
                    };
                    root.normalize_with(file)
                })
                .collect(),
            None => {
                let mut found = Vec::new();
                walk(&workspace_root(root), &mut found);
                found
            }
        };
        let mut discovered = Discovered::default();
        let mut loaded = HashSet::new();
        for file in files {
            discovered.load_project(&file, true, packages, &mut loaded);
        }
        for projects in discovered.by_dir.values_mut() {
            projects.sort_by(|a, b| locale_compare(&a.file, &b.file));
        }
        discovered
    }

    /// `file` as a project under its own directory, with the projects it
    /// references (one level, as tsconfck parses them); a config that does
    /// not parse, or whose reference does not, is no project (the plugin
    /// logs the error and goes on).
    fn load_project(
        &mut self,
        file: &Path,
        with_references: bool,
        packages: &Resolver,
        loaded: &mut HashSet<PathBuf>,
    ) {
        if !loaded.insert(file.to_path_buf()) {
            return;
        }
        let Some(chain) = extends_chain(file, packages) else {
            return;
        };
        if with_references {
            let references: Vec<PathBuf> = chain[0]
                .config
                .references
                .iter()
                .map(|reference| {
                    let path = if ends_with_json(&reference.path) {
                        reference.path.clone()
                    } else {
                        reference.path.join("tsconfig.json")
                    };
                    chain[0].dir.normalize_with(path)
                })
                .collect();
            if references
                .iter()
                .any(|r| !loaded.contains(r) && extends_chain(r, packages).is_none())
            {
                return;
            }
            for reference in references {
                self.load_project(&reference, false, packages, loaded);
            }
        }
        if let Some(project) = Project::new(&chain) {
            self.by_dir
                .entry(chain[0].dir.clone())
                .or_default()
                .push(Arc::new(project));
        }
    }
}

/// tsconfck's `findAll`: every config file under `dir`, `node_modules` and
/// `.git` directories skipped, symbolic links not followed.
fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        if kind.is_dir() {
            if name != "node_modules" && name != ".git" {
                walk(&entry.path(), found);
            }
        } else if kind.is_file() && CONFIG_NAMES.iter().any(|config| name == *config) {
            found.push(entry.path());
        }
    }
}

/// Vite's `searchForWorkspaceRoot(root)`: the nearest directory at or above
/// the root with a workspace marker (`pnpm-workspace.yaml`, `lerna.json`,
/// a package.json with `workspaces`, a deno.json with `workspace`), else
/// the nearest with a package.json, else the root.
fn workspace_root(root: &Path) -> PathBuf {
    let package_root = root
        .ancestors()
        .find(|dir| dir.join("package.json").exists())
        .unwrap_or(root);
    root.ancestors()
        .find(|dir| {
            ["pnpm-workspace.yaml", "lerna.json"]
                .iter()
                .any(|file| dir.join(file).exists())
                || json_field_truthy(&dir.join("package.json"), "workspaces")
                || ["deno.json", "deno.jsonc"]
                    .iter()
                    .any(|file| json_field_truthy(&dir.join(file), "workspace"))
        })
        .unwrap_or(package_root)
        .to_path_buf()
}

/// Whether `file` parses as JSON with a truthy `field`, as Vite reads a
/// workspace marker (`JSON.parse`: a comment fails it).
fn json_field_truthy(file: &Path, field: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    match json.get(field) {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn ends_with_json(path: &Path) -> bool {
    path.to_string_lossy().ends_with(".json")
}

/// The plugin's `relativeImportRE`: `.`, `..` and what they lead.
fn is_relative(specifier: &str) -> bool {
    let rest = specifier
        .strip_prefix("..")
        .or_else(|| specifier.strip_prefix('.'));
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// One config file as written, before any `extends` merge.
struct Raw {
    file: PathBuf,
    dir: PathBuf,
    config: TsConfig,
}

impl Raw {
    fn read(file: &Path) -> Option<Raw> {
        let text = std::fs::read_to_string(file).ok()?;
        let mut config = TsConfig::parse(false, file, file, text).ok()?;
        // tsconfck's defaults for a jsconfig.json.
        if file.file_name().is_some_and(|name| name == "jsconfig.json")
            && config.compiler_options.allow_js.is_none()
        {
            config.compiler_options.allow_js = Some(true);
        }
        Some(Raw {
            file: file.to_path_buf(),
            dir: file.parent()?.to_path_buf(),
            config,
        })
    }

    fn extends(&self) -> Vec<String> {
        match &self.config.extends {
            None => Vec::new(),
            Some(ExtendsField::Single(one)) => vec![one.clone()],
            // TypeScript 5 reads `["a", "b"]` as b extending a: the later
            // entry wins, so it comes first.
            Some(ExtendsField::Multiple(many)) => many.iter().rev().cloned().collect(),
        }
    }
}

/// `file` and the configs it extends, in tsconfck's order (the file, then
/// each base depth first, a later `extends` entry ahead of an earlier one):
/// an option is the first config's in the chain that writes it. None where
/// tsconfck's parse fails: an unreadable file, an `extends` that does not
/// resolve, a cycle.
fn extends_chain(file: &Path, packages: &Resolver) -> Option<Vec<Raw>> {
    fn push(
        file: &Path,
        packages: &Resolver,
        chain: &mut Vec<Raw>,
        branch: &mut Vec<PathBuf>,
    ) -> bool {
        if branch.iter().any(|f| f == file) {
            return false;
        }
        let Some(raw) = Raw::read(file) else {
            return false;
        };
        let bases: Option<Vec<PathBuf>> = raw
            .extends()
            .iter()
            .map(|specifier| resolve_extends(specifier, &raw.file, packages))
            .collect();
        let Some(bases) = bases else {
            return false;
        };
        chain.push(raw);
        branch.push(file.to_path_buf());
        let ok = bases.iter().all(|base| push(base, packages, chain, branch));
        branch.pop();
        ok
    }
    let mut chain = Vec::new();
    push(file, packages, &mut chain, &mut Vec::new()).then_some(chain)
}

/// tsconfck's `resolveExtends`: Node's `require.resolve` of the specifier
/// from the config (a relative path as is or with `.json`; a package's file
/// through `packages`), then `<package>/tsconfig.json`.
fn resolve_extends(specifier: &str, from: &Path, packages: &Resolver) -> Option<PathBuf> {
    let dir = from.parent()?;
    let specifier = if specifier == "." || specifier == ".." {
        format!("{specifier}/tsconfig.json")
    } else {
        specifier.to_string()
    };
    if specifier.starts_with('.') || specifier.starts_with('/') {
        let candidate = dir.normalize_with(&specifier);
        if candidate.is_file() {
            return Some(candidate);
        }
        let with_json = PathBuf::from(format!("{}.json", candidate.display()));
        return with_json.is_file().then_some(with_json);
    }
    [specifier.clone(), format!("{specifier}/tsconfig.json")]
        .iter()
        .find_map(|candidate| {
            packages
                .resolve(dir, candidate)
                .ok()
                .map(oxc_resolver::Resolution::into_path_buf)
        })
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
    file: PathBuf,
    /// The config's directory: the plugin matches `include` and `exclude`
    /// against an importer's path relative to it.
    dir: PathBuf,
    /// `allowJs`, or a jsconfig: the plugin maps for any module, not only
    /// a TypeScript one.
    any_module: bool,
    /// `include` and `exclude` (with `outDir`) as the plugin compiles
    /// them (`getIncluder`): globrex regexes over the importer's path
    /// relative to the config's directory, an inherited entry rebased onto
    /// it as tsconfck rebases it. `None` where the plugin includes every
    /// importer: both lists written empty and no `outDir`.
    globs: Option<(Vec<regress::Regex>, Vec<regress::Regex>)>,
    /// `paths` in the plugin's order.
    mappings: Vec<Mapping>,
    base_url: Option<PathBuf>,
}

/// One `paths` key: the literal parts between its `*`s (one part for a key
/// without one), and its targets, absolute, a `*` standing for a match.
struct Mapping {
    parts: Vec<String>,
    targets: Vec<PathBuf>,
}

impl Project {
    /// The plugin's resolver for the config `chain[0]` with what it
    /// inherits, or None where the plugin keeps none: no file can match
    /// it, or it has neither `paths` nor `baseUrl`.
    fn new(chain: &[Raw]) -> Option<Project> {
        let child = chain.first()?;
        let files = chain.iter().find_map(|raw| raw.config.files.as_deref());
        let include = chain
            .iter()
            .find_map(|raw| raw.config.include.as_deref().map(|list| (raw, list)));
        if matches!(files, Some([])) && include.is_none_or(|(_, list)| list.is_empty()) {
            return None;
        }
        let option = |pick: fn(&TsConfig) -> Option<&Path>| {
            chain
                .iter()
                .find_map(|raw| pick(&raw.config).map(|value| (raw, value)))
        };
        let base_url = option(|c| c.compiler_options.base_url.as_deref())
            .map(|(raw, base_url)| anchor_at(&raw.dir, child, base_url));
        let paths = chain
            .iter()
            .find_map(|raw| raw.config.compiler_options.paths.as_ref().map(|p| (raw, p)));
        if paths.is_none() && base_url.is_none() {
            return None;
        }
        // `resolvePathsRootDir`: the baseUrl, else the directory of the
        // config that writes the paths.
        let paths_root = base_url
            .clone()
            .unwrap_or_else(|| paths.map_or(child.dir.clone(), |(raw, _)| raw.dir.clone()));
        let mut mappings: Vec<Mapping> = paths
            .map(|(_, paths)| paths)
            .into_iter()
            .flat_map(|paths| paths.iter())
            .map(|(key, targets)| Mapping {
                parts: key.split('*').map(str::to_string).collect(),
                targets: targets
                    .iter()
                    .map(|target| anchor_at(&paths_root, child, target))
                    .collect(),
            })
            .collect();
        // `getPrefixLength`: the text ahead of the first `*`, none for a
        // key without one (`substr(0, -1)` is empty), longest first, the
        // written order kept between equals (a stable sort).
        mappings.sort_by_key(|m| {
            std::cmp::Reverse(if m.parts.len() > 1 {
                m.parts[0].len()
            } else {
                0
            })
        });
        // `getIncluder(include, exclude, outDir)`: the plugin's defaults
        // stand in for a list not written, `outDir` joins the exclusions,
        // and two empty lists include every importer.
        let mut include_globs = Vec::new();
        match include {
            Some((raw, list)) => {
                for entry in list {
                    include_globs.extend(glob_patterns(raw, child, entry, false));
                }
            }
            None => include_globs.extend(glob_patterns(child, child, Path::new("**/*"), false)),
        }
        let mut exclude_globs = Vec::new();
        match chain
            .iter()
            .find_map(|raw| raw.config.exclude.as_deref().map(|list| (raw, list)))
        {
            Some((raw, list)) => {
                for entry in list {
                    exclude_globs.extend(glob_patterns(raw, child, entry, false));
                }
            }
            None => {
                for entry in ["**/node_modules", "**/bower_components", "**/jspm_packages"] {
                    exclude_globs.extend(glob_patterns(child, child, Path::new(entry), false));
                }
            }
        }
        if let Some((raw, out_dir)) = option(|c| c.compiler_options.out_dir.as_deref()) {
            exclude_globs.extend(glob_patterns(raw, child, out_dir, true));
        }
        let globs = (!include_globs.is_empty() || !exclude_globs.is_empty())
            .then(|| (compile_globs(&include_globs), compile_globs(&exclude_globs)));
        let any_module = chain
            .iter()
            .find_map(|raw| raw.config.compiler_options.allow_js)
            == Some(true)
            || child
                .file
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("jsconfig."));
        Some(Project {
            file: child.file.clone(),
            dir: child.dir.clone(),
            any_module,
            globs,
            mappings,
            base_url,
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
    /// `include` and `exclude`.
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
        let Some((include, exclude)) = &self.globs else {
            return true;
        };
        // `relative(configDir, importerFile)`, then `./` ahead of a path
        // that does not start with `./` or `../`.
        let relative = relative_posix(&self.dir, importer);
        let id = if relative == ".." || relative.starts_with("../") {
            relative
        } else {
            format!("./{relative}")
        };
        let matches = |globs: &[regress::Regex]| globs.iter().any(|glob| glob.find(&id).is_some());
        matches(include) && !matches(exclude)
    }

    fn by_paths(&self, id: &str, resolve: &dyn Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
        self.mappings.iter().find_map(|mapping| {
            let matched = mapping.matches(id)?;
            mapping.targets.iter().find_map(|target| {
                // Each `*` of the target takes the match in turn, the last
                // match every `*` past them (the whole id for a key
                // without a `*`).
                let mut candidate = String::new();
                for (i, piece) in target.to_string_lossy().split('*').enumerate() {
                    if i > 0 {
                        let filled = matched.get(i - 1).or_else(|| matched.last());
                        candidate.push_str(filled.unwrap_or(&id));
                    }
                    candidate.push_str(piece);
                }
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

impl Mapping {
    /// The texts the key's `*`s stand for in `id` (none for a key without
    /// one), as the plugin's `^key$` with each `*` a greedy `(.+)` matches.
    fn matches<'a>(&self, id: &'a str) -> Option<Vec<&'a str>> {
        let [first, stars @ ..] = self.parts.as_slice() else {
            return None;
        };
        if stars.is_empty() {
            return (id == first).then(Vec::new);
        }
        let rest = id.strip_prefix(first.as_str())?;
        let mut captures = Vec::new();
        greedy(rest, stars, &mut captures).then_some(captures)
    }
}

/// Whether `text` is `(.+)parts[0](.+)parts[1]…(.+)parts[last]` to its end,
/// each group the longest the rest allows, pushed on `captures`.
fn greedy<'a>(text: &'a str, parts: &[String], captures: &mut Vec<&'a str>) -> bool {
    let [part, rest @ ..] = parts else {
        return false;
    };
    if rest.is_empty() {
        return match text.strip_suffix(part.as_str()) {
            Some(capture) if !capture.is_empty() => {
                captures.push(capture);
                true
            }
            _ => false,
        };
    }
    for at in (1..=text.len()).rev() {
        if !text.is_char_boundary(at) || !text[at..].starts_with(part.as_str()) {
            continue;
        }
        captures.push(&text[..at]);
        if greedy(&text[at + part.len()..], rest, captures) {
            return true;
        }
        captures.pop();
    }
    false
}

/// `value` as written, absolute: at `dir` (the directory of the config
/// that writes it, or the `paths` root), or at the config being read
/// (`child`) for `${configDir}` (tsconfck's `replaceTokens`: the bare
/// token, or the token and a slash, is that directory itself).
fn anchor_at(dir: &Path, child: &Raw, value: &Path) -> PathBuf {
    let text = value.to_string_lossy();
    if let Some(rest) = text.strip_prefix(CONFIG_DIR) {
        match rest.trim_start_matches('/') {
            "" => child.dir.clone(),
            rest => child.dir.normalize_with(rest),
        }
    } else if value.is_absolute() {
        value.normalize()
    } else {
        dir.normalize_with(value)
    }
}

/// The plugin's glob patterns for one `include`, `exclude` or `outDir`
/// entry (`addCompiledGlob`), over the importer's path relative to the
/// config's directory: a glob as written, a path as the directory under it
/// (and the file itself when it has an extension). The entry gets there as
/// the plugin reads it: the config's own entry as written (its globs are
/// literal: `src/./a` names no directory; an `outDir` goes through Vite's
/// `normalizePath`), an entry inherited from another config rebased onto
/// the extending one as tsconfck rebases it (`posix.join(relative(child,
/// base), entry)`, normalized with a trailing slash kept: a base in the
/// parent directory makes `**/*` into `../**/*`, which then matches no
/// importer under the child), `${configDir}` as the extending config's
/// directory and an absolute entry relative to that directory
/// (`ensureRelative`, `path.relative`: normalized).
fn glob_patterns(raw: &Raw, child: &Raw, entry: &Path, out_dir: bool) -> Vec<String> {
    let text = entry.to_string_lossy();
    let written = match text.strip_prefix(CONFIG_DIR) {
        Some(rest) => normalize_posix(rest),
        None if entry.is_absolute() => relative_posix(&child.dir, &entry.normalize()),
        None if raw.file != child.file => join_posix(&relative_posix(&child.dir, &raw.dir), &text),
        None if out_dir => join_posix("", &text),
        None => text.into_owned(),
    };
    // `relativeImportRE.test(glob) ? glob : "./" + glob`.
    let relative = if is_relative(&written) {
        written.clone()
    } else {
        format!("./{written}")
    };
    let last = written.rsplit('/').next().unwrap_or("");
    if last.contains('*') {
        return vec![relative];
    }
    let mut patterns = vec![format!("{relative}/**")];
    // `/\.\w+$/`: a file name.
    if last.rsplit_once('.').is_some_and(|(_, ext)| {
        !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }) {
        patterns.push(relative);
    }
    patterns
}

/// `path.posix.join(a, b)` of two relative paths: the two joined by a
/// slash (an empty one dropped), normalized, a trailing slash kept.
fn join_posix(a: &str, b: &str) -> String {
    let joined = match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}/{b}"),
    };
    let mut out = normalize_posix(&joined);
    if out.is_empty() {
        out.push('.');
    }
    if joined.ends_with('/') {
        out.push('/');
    }
    out
}

/// `path.posix.normalize` of a relative path, its trailing slash aside:
/// `.` and empty segments go, `..` takes the segment before it unless that
/// is a `..` too.
fn normalize_posix(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => match out.last() {
                Some(&last) if last != ".." => {
                    out.pop();
                }
                _ => out.push(".."),
            },
            _ => out.push(segment),
        }
    }
    out.join("/")
}

/// `path.relative(from, to)` of two absolute paths, in posix form: lexical,
/// empty for the same path.
fn relative_posix(from: &Path, to: &Path) -> String {
    let from: Vec<String> = from
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let to: Vec<String> = to
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out: Vec<&str> = std::iter::repeat_n("..", from.len() - common).collect();
    out.extend(to[common..].iter().map(String::as_str));
    out.join("/")
}

/// The patterns compiled as the plugin compiles them (`compileGlob`); one
/// that does not compile is dropped (the plugin throws on it, and no such
/// config loads).
fn compile_globs(patterns: &[String]) -> Vec<regress::Regex> {
    patterns
        .iter()
        .filter_map(|pattern| regress::Regex::new(&globrex(pattern)).ok())
        .collect()
}

/// globrex 0.1.2's regex for `glob` under the plugin's options (`extended`
/// and `globstar`, not `strict`), character by character as it builds it:
/// `*` matches within a segment, `**` on its own between slashes any run of
/// segments (glued to text it is a `*`), `?` any one character (a slash
/// too), `[...]` a class, `{a,b}` alternatives, `+(a)`, `@(a)`, `!(a)`,
/// `?(a)` and `*(a)` the extended groups, a doubled slash an optional one.
fn globrex(glob: &str) -> String {
    const GLOBSTAR: &str = "((?:[^/]*(?:/|$))*)";
    const WILDCARD: &str = "([^/]*)";
    let chars: Vec<char> = glob.chars().collect();
    let mut regex = String::from("^");
    let mut in_group = false;
    let mut in_range = false;
    let mut ext: Vec<char> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let n = chars.get(i + 1).copied();
        match c {
            '\\' | '$' | '^' | '.' | '=' => {
                regex.push('\\');
                regex.push(c);
            }
            '/' => {
                regex.push_str("\\/");
                if n == Some('/') {
                    regex.push('?');
                }
            }
            '(' | '|' if !ext.is_empty() => regex.push(c),
            '(' | '|' => {
                regex.push('\\');
                regex.push(c);
            }
            ')' => match ext.pop() {
                Some('@') => regex.push_str("){1}"),
                Some('!') => regex.push_str(")([^/]*)"),
                Some(kind) => {
                    regex.push(')');
                    regex.push(kind);
                }
                None => regex.push_str("\\)"),
            },
            '+' | '@' | '?' | '*' if n == Some('(') => ext.push(c),
            '+' => regex.push_str("\\+"),
            '!' if in_range => regex.push('^'),
            '!' if n == Some('(') => {
                ext.push(c);
                regex.push_str("(?!");
                i += 1;
            }
            '!' => regex.push_str("\\!"),
            '?' => regex.push('.'),
            '[' if in_range && n == Some(':') => {
                // A POSIX class: `[[:alnum:]]`, `[[:space:]]`, `[[:digit:]]`.
                let mut value = String::new();
                i += 2;
                while i < chars.len() && chars[i] != ':' {
                    value.push(chars[i]);
                    i += 1;
                }
                match value.as_str() {
                    "alnum" => regex.push_str("(\\w|\\d)"),
                    "space" => regex.push_str("\\s"),
                    "digit" => regex.push_str("\\d"),
                    _ => {}
                }
                i += 1;
            }
            '[' => {
                in_range = true;
                regex.push(c);
            }
            ']' => {
                in_range = false;
                regex.push(c);
            }
            '{' => {
                in_group = true;
                regex.push('(');
            }
            '}' => {
                in_group = false;
                regex.push(')');
            }
            ',' if in_group => regex.push('|'),
            ',' => regex.push_str("\\,"),
            '*' => {
                let prev = i.checked_sub(1).map(|at| chars[at]);
                let mut stars = 1;
                while chars.get(i + 1) == Some(&'*') {
                    stars += 1;
                    i += 1;
                }
                let next = chars.get(i + 1).copied();
                let globstar = stars > 1
                    && matches!(prev, None | Some('/'))
                    && matches!(next, None | Some('/'));
                if globstar {
                    regex.push_str(GLOBSTAR);
                    // The slash after it is the globstar's.
                    i += 1;
                } else {
                    regex.push_str(WILDCARD);
                }
            }
            _ => regex.push(c),
        }
        i += 1;
    }
    regex.push('$');
    regex
}

/// JavaScript's `localeCompare` on two paths, as ICU's root collation (the
/// plugin's `sortProjects`) orders them: character by character at the
/// primary level first (punctuation in its order, then digits, then letters
/// with case set aside), then by case alone between names equal there,
/// lower case first. Exact for ASCII names; a character beyond ASCII sorts
/// after them by code point.
fn locale_compare(a: &Path, b: &Path) -> std::cmp::Ordering {
    const PUNCTUATION: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    let primary = |c: char| match c {
        c if c.is_ascii_alphabetic() => 0x200 + c.to_ascii_lowercase() as u32,
        c if c.is_ascii_digit() => 0x100 + c as u32,
        c if c.is_ascii() => PUNCTUATION.find(c).map_or(0x80 + c as u32, |at| at as u32),
        c => 0x1000 + c as u32,
    };
    let tertiary = |c: char| c.is_ascii_uppercase();
    let a = a.to_string_lossy();
    let b = b.to_string_lossy();
    a.chars()
        .map(primary)
        .cmp(b.chars().map(primary))
        .then_with(|| a.chars().map(tertiary).cmp(b.chars().map(tertiary)))
}

fn is_declaration(file: &Path) -> bool {
    file.to_string_lossy().ends_with(".d.ts")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The regex globrex 0.1.2 builds for each glob under the plugin's
    // options, as its `.regex.source` prints it (with `/` unescaped).
    #[test]
    fn globrex_builds_the_packages_regex() {
        for (glob, regex) in [
            ("./src/*//**", r"^\.\/src\/([^/]*)\/?\/((?:[^/]*(?:/|$))*)$"),
            (
                "./src/**//**",
                r"^\.\/src\/((?:[^/]*(?:/|$))*)\/((?:[^/]*(?:/|$))*)$",
            ),
            ("./**/*", r"^\.\/((?:[^/]*(?:/|$))*)([^/]*)$"),
            (
                "./**/node_modules/**",
                r"^\.\/((?:[^/]*(?:/|$))*)node_modules\/((?:[^/]*(?:/|$))*)$",
            ),
            ("./src/**.ts", r"^\.\/src\/([^/]*)\.ts$"),
            ("./src?a/**", r"^\.\/src.a\/((?:[^/]*(?:/|$))*)$"),
            ("./src/{a,b}/**", r"^\.\/src\/(a|b)\/((?:[^/]*(?:/|$))*)$"),
            ("./src/[!a-c]/**", r"^\.\/src\/[^a-c]\/((?:[^/]*(?:/|$))*)$"),
            ("./src/+(a|b)/**", r"^\.\/src\/(a|b)+\/((?:[^/]*(?:/|$))*)$"),
            (
                "./src/!(a)/**",
                r"^\.\/src\/(?!a)([^/]*)\/((?:[^/]*(?:/|$))*)$",
            ),
            ("./src/@(a)/**", r"^\.\/src\/(a){1}\/((?:[^/]*(?:/|$))*)$"),
            ("./a.b.ts", r"^\.\/a\.b\.ts$"),
            (".//**", r"^\.\/?\/((?:[^/]*(?:/|$))*)$"),
            (
                "./src/[[:alnum:]]/**",
                r"^\.\/src\/[(\w|\d)]\/((?:[^/]*(?:/|$))*)$",
            ),
            (
                "./$^.=\\(|)+!,/**",
                r"^\.\/\$\^\.\=\\\(\|\)\+\!\,\/((?:[^/]*(?:/|$))*)$",
            ),
        ] {
            assert_eq!(globrex(glob), regex, "{glob}");
            assert!(regress::Regex::new(&globrex(glob)).is_ok(), "{glob}");
        }
    }

    // File names in the order `localeCompare` (ICU, en-US) puts them.
    #[test]
    fn locale_compare_orders_names_as_icu_does() {
        let sorted = [
            "a b",
            "a_b",
            "a-b",
            "ab",
            "aB",
            "Ab",
            "jsconfig.json",
            "tsconfig_x.json",
            "tsconfig-a.json",
            "tsconfig.a-b.json",
            "tsconfig.a.json",
            "tsconfig.A.json",
            "tsconfig.ab-.json",
            "tsconfig.ab.json",
            "tsconfig.app.json",
            "tsconfig.Build.json",
            "tsconfig.json",
            "Tsconfig.json",
            "tsconfig.node.json",
            "tsconfig1.json",
        ];
        let mut names = sorted;
        names.reverse();
        names.sort_by(|a, b| locale_compare(Path::new(a), Path::new(b)));
        assert_eq!(names, sorted);
    }

    // `path.posix.join` and `normalize` as tsconfck rebases an entry: a
    // trailing slash kept, an empty result `.`.
    #[test]
    fn join_posix_keeps_a_trailing_slash() {
        for (a, b, joined) in [
            ("..", "src/", "../src/"),
            ("..", "", ".."),
            ("", "./", "./"),
            ("", "a/../", "./"),
            ("", "", "."),
            ("..", "src/./a/", "../src/a/"),
            ("", "src//a", "src/a"),
        ] {
            assert_eq!(join_posix(a, b), joined, "join({a:?}, {b:?})");
        }
    }
}
