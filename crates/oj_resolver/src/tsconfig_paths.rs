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

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock, Weak};

use oxc_resolver::{ExtendsField, PathUtil, Resolver, TsConfig};

/// The config files the plugin discovers (its `configNames` default).
const CONFIG_NAMES: [&str; 2] = ["tsconfig.json", "jsconfig.json"];
/// TypeScript's template for the directory of the config being read.
const CONFIG_DIR: &str = "${configDir}";

/// A config file the stand-in read and dropped, as the plugin drops one
/// tsconfck cannot parse (it logs the file and the cause and goes on without
/// it): the project file the plugin asked for, and the cause in tsconfck's
/// words, which names the file at fault when it is another (a base the
/// `extends` leads to, a referenced project).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TsconfigError {
    pub file: PathBuf,
    pub cause: String,
}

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
    /// The plugin's `projects` option as the files it names, resolved
    /// against the root (a directory names its tsconfig.json), each once in
    /// written order (the plugin reads its list through a `Set`); None
    /// discovers them.
    projects: Option<Vec<PathBuf>>,
    /// The projects, read on the first mapping and dropped by
    /// [`Self::clear`]: a read lock per mapping (the resolves of a bundle
    /// run in parallel), the write lock for the one read.
    discovered: RwLock<Option<Arc<Discovered>>>,
}

impl StandIn {
    /// The stand-in for `root` under `projects`, one per process while any
    /// resolver holds it: a dev server builds several resolvers of one root
    /// (the client's, the SSR's, the externals', the bundle's), and the
    /// plugin's discovery walks the workspace and parses every config, so
    /// they share one, and one clear drops it for all of them.
    pub(crate) fn shared(root: &Path, projects: Option<&[PathBuf]>) -> Arc<StandIn> {
        type Key = (PathBuf, Option<Vec<PathBuf>>);
        static SHARED: LazyLock<Mutex<HashMap<Key, Weak<StandIn>>>> =
            LazyLock::new(Default::default);
        let projects = projects.map(|projects| {
            let mut files: Vec<PathBuf> = Vec::with_capacity(projects.len());
            for project in projects {
                let file = if ends_with_json(project) {
                    project.clone()
                } else {
                    project.join("tsconfig.json")
                };
                let file = root.normalize_with(file);
                // Two spellings of one file (`./a`, `./a/tsconfig.json`)
                // name one project.
                if !files.contains(&file) {
                    files.push(file);
                }
            }
            files
        });
        let key = (root.to_path_buf(), projects);
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(alive) = shared.get(&key).and_then(Weak::upgrade) {
            return alive;
        }
        shared.retain(|_, stand_in| stand_in.strong_count() > 0);
        let stand_in = Arc::new(StandIn {
            root: key.0.clone(),
            projects: key.1.clone(),
            discovered: RwLock::new(None),
        });
        shared.insert(key, Arc::downgrade(&stand_in));
        stand_in
    }

    pub(crate) fn clear(&self) {
        *self
            .discovered
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Whether a change to `path` (created, removed or edited) can change
    /// what the stand-in discovers, as Vite's own tsconfig watch judges a
    /// change (`reloadOnTsconfigChange`: the file by name, or one tsconfck
    /// parsed): a `tsconfig*.json` or `jsconfig*.json`, a file the
    /// `projects` option names, a file the discovery read or looked for (a
    /// base an `extends` leads to, a reference), or a directory holding one.
    /// A workspace marker is none: the workspace root is found once per
    /// process ([`crate::workspace_root`]).
    pub(crate) fn affected_by(&self, path: &Path) -> bool {
        if path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(is_config_name)
        {
            return true;
        }
        let holds = |file: &PathBuf| file.starts_with(path);
        if self.projects.iter().flatten().any(holds) {
            return true;
        }
        let discovered = self
            .discovered
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        discovered
            .as_ref()
            .is_some_and(|discovered| discovered.touched.iter().any(holds))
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
        let discovered = self.discovered(packages);
        let projects = discovered.projects_for(importer)?;
        for project in projects.iter() {
            match project.map(id, resolve) {
                Mapped::File(file) if query.is_empty() => return Some(file),
                Mapped::File(file) => {
                    return Some(PathBuf::from(format!("{}{query}", file.display())))
                }
                Mapped::NotFound => return None,
                Mapped::Declaration => {}
            }
        }
        None
    }

    /// The config files the stand-in dropped, read now if not yet (or not
    /// since [`Self::clear`]), in discovery order.
    pub(crate) fn errors(&self, packages: &Resolver) -> Vec<TsconfigError> {
        self.discovered(packages).failures.clone()
    }

    /// [`Self::errors`] for the line the dev server prints: the failures
    /// once per discovery, whichever resolver of the root asks first (each
    /// asks after its construction; the plugin logs a failure once), and
    /// again once a change drops the discovery.
    pub(crate) fn unreported_errors(&self, packages: &Resolver) -> Vec<TsconfigError> {
        let discovered = self.discovered(packages);
        if discovered.reported.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        discovered.failures.clone()
    }

    fn discovered(&self, packages: &Resolver) -> Arc<Discovered> {
        if let Some(discovered) = &*self
            .discovered
            .read()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Arc::clone(discovered);
        }
        let mut slot = self
            .discovered
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        // Another mapping may have read them while this one waited.
        if let Some(discovered) = &*slot {
            return Arc::clone(discovered);
        }
        let discovered = Arc::new(Discovered::load(
            &self.root,
            self.projects.as_deref(),
            packages,
        ));
        *slot = Some(Arc::clone(&discovered));
        discovered
    }
}

/// `tsconfig.json`, `jsconfig.json` and the names beside them
/// (`tsconfig.app.json`, `tsconfig.base.json`): a file a project extends,
/// references or is, by its name alone.
fn is_config_name(name: &str) -> bool {
    name.ends_with(".json") && (name.starts_with("tsconfig") || name.starts_with("jsconfig"))
}

/// The plugin's projects, as its eager discovery files them.
#[derive(Default)]
struct Discovered {
    /// Each directory's projects, in the plugin's `sortProjects` order
    /// (`localeCompare` on the file names).
    by_dir: HashMap<PathBuf, Vec<Arc<Project>>>,
    /// Whether any project maps for any module (`allowJs`, a jsconfig).
    /// With none, an importer that is no TypeScript file is no project's,
    /// and its imports skip the walk: a package's `.js` files import more
    /// than the app's modules do.
    any_module: bool,
    /// The files that are no project because tsconfck's parse of them
    /// fails, each once, in the order they were tried.
    failures: Vec<TsconfigError>,
    /// Whether [`StandIn::unreported_errors`] handed the failures out.
    reported: AtomicBool,
    /// Every file the discovery read or looked for (a project, a base an
    /// `extends` leads to or would, a reference): a change to one, or to a
    /// directory above one, is a change to the discovery.
    touched: HashSet<PathBuf>,
    /// The projects that apply to each importer asked about so far, in the
    /// order the plugin tries them: the importer's directory's, then each
    /// parent's. An importer's projects are matched once (the directory
    /// walk, the extension, the `include` and `exclude` globs), not once
    /// per import it has.
    importers: RwLock<HashMap<PathBuf, Arc<[Arc<Project>]>>>,
}

impl Discovered {
    fn load(root: &Path, projects: Option<&[PathBuf]>, packages: &Resolver) -> Discovered {
        let files: Vec<PathBuf> = match projects {
            Some(projects) => projects.to_vec(),
            None => {
                let mut found = Vec::new();
                walk(&crate::workspace_root(root), &mut found);
                found
            }
        };
        let mut discovered = Discovered::default();
        let mut loaded = HashMap::new();
        for file in files {
            discovered.load_project(&file, true, packages, &mut loaded);
        }
        for projects in discovered.by_dir.values_mut() {
            projects.sort_by(|a, b| locale_compare(&a.file, &b.file));
        }
        discovered.any_module = discovered
            .by_dir
            .values()
            .flatten()
            .any(|project| project.any_module);
        discovered
    }

    /// The projects that apply to `importer`, in the order they are tried,
    /// or None where none can: an importer whose extension no project maps
    /// for (every project's first test, hoisted ahead of the walk), or one
    /// without a directory.
    fn projects_for(&self, importer: &Path) -> Option<Arc<[Arc<Project>]>> {
        if !extension_supported(importer, self.any_module) {
            return None;
        }
        if let Some(projects) = self
            .importers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(importer)
        {
            return Some(Arc::clone(projects));
        }
        let dir = importer.parent()?;
        let mut applicable = Vec::new();
        for ancestor in dir.ancestors() {
            // The plugin stops short of the file system root.
            if ancestor.parent().is_none() {
                break;
            }
            let Some(projects) = self.by_dir.get(ancestor) else {
                continue;
            };
            applicable.extend(
                projects
                    .iter()
                    .filter(|project| project.applies_to(importer))
                    .cloned(),
            );
        }
        let applicable: Arc<[Arc<Project>]> = applicable.into();
        self.importers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(importer.to_path_buf(), Arc::clone(&applicable));
        Some(applicable)
    }

    /// `file` as a project under its own directory, with the projects it
    /// references (one level, as tsconfck parses them) when
    /// `with_references`: a discovered config or a `projects` entry comes
    /// with them, a reference without. A config that does not parse is no
    /// project; one whose reference does not parse is none as a project
    /// (tsconfck's parse of it fails on the reference, and keeps failing
    /// however often it is asked for) but still one as another's reference
    /// (parsed as far as its `extends`). Each failure is recorded once (the
    /// plugin logs the error and goes on). `loaded` holds every file tried,
    /// with its parse: a file is read once per discovery whether it comes
    /// up as a project, as a reference or as both, and a file first reached
    /// as a reference and then found as a project loads its references
    /// then, so what is filed does not depend on the order the files come
    /// in (with the plugin it depends on which parse finishes first).
    fn load_project(
        &mut self,
        file: &Path,
        with_references: bool,
        packages: &Resolver,
        loaded: &mut HashMap<PathBuf, Tried>,
    ) -> Option<String> {
        let mut tried = loaded.get(file).cloned().unwrap_or_default();
        if with_references {
            if let Some(Some(cause)) = &tried.references {
                return Some(cause.clone());
            }
        }
        let references_due = with_references && tried.references.is_none();
        if tried.projected && !references_due {
            return tried.failed().cloned();
        }
        if references_due {
            tried.references = Some(None);
        }
        let chain = match tried.chain_of(file, packages, &mut self.touched) {
            Ok(chain) => chain,
            Err(cause) => {
                if !tried.projected {
                    tried.projected = true;
                    self.failures.push(TsconfigError {
                        file: file.to_path_buf(),
                        cause: cause.clone(),
                    });
                }
                loaded.insert(file.to_path_buf(), tried);
                return Some(cause);
            }
        };
        if references_due {
            // On record, parse included, before the references load: a
            // reference to the file itself finds it tried.
            loaded.insert(file.to_path_buf(), tried.clone());
        }
        let failed_reference = if references_due {
            self.load_references(&chain, packages, loaded).err()
        } else {
            None
        };
        if let Some(cause) = &failed_reference {
            tried.references = Some(Some(cause.clone()));
            self.failures.push(TsconfigError {
                file: file.to_path_buf(),
                cause: cause.clone(),
            });
        }
        if !tried.projected && (!with_references || failed_reference.is_none()) {
            if let Some(project) = Project::new(&chain) {
                self.by_dir
                    .entry(chain[0].dir.clone())
                    .or_default()
                    .push(Arc::new(project));
            }
            tried.projected = true;
        }
        loaded.insert(file.to_path_buf(), tried);
        failed_reference
    }

    /// The projects `chain[0]` references, loaded as references. tsconfck
    /// parses every reference (as far as its `extends`) before the solution
    /// counts: one that fails fails the solution, and none of its references
    /// enters through it.
    fn load_references(
        &mut self,
        chain: &[Raw],
        packages: &Resolver,
        loaded: &mut HashMap<PathBuf, Tried>,
    ) -> Result<(), String> {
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
        for reference in &references {
            // The parse stays on record for the load below and for the
            // file's own turn as a project.
            let tried = loaded.entry(reference.clone()).or_default();
            tried.chain_of(reference, packages, &mut self.touched)?;
        }
        for reference in references {
            self.load_project(&reference, false, packages, loaded);
        }
        Ok(())
    }
}

/// What loading a config file came to so far ([`Discovered::load_project`]).
#[derive(Clone, Default)]
struct Tried {
    /// The file with the configs its `extends` leads to, parsed once per
    /// discovery, or why tsconfck's parse of it fails (an unreadable file,
    /// a base that does not resolve), which fails it as a project and as a
    /// reference alike; None before any load read it.
    chain: Option<Result<Arc<[Raw]>, String>>,
    /// Whether the project step ran: filed under its directory where it
    /// has `paths` or a `baseUrl`, or its parse failure recorded.
    projected: bool,
    /// Whether its references were tried (a project's are, a reference's
    /// are not), and the failure of one.
    references: Option<Option<String>>,
}

impl Tried {
    /// The file's chain, read now if no load read it yet.
    fn chain_of(
        &mut self,
        file: &Path,
        packages: &Resolver,
        touched: &mut HashSet<PathBuf>,
    ) -> Result<Arc<[Raw]>, String> {
        self.chain
            .get_or_insert_with(|| extends_chain(file, packages, touched).map(Arc::from))
            .clone()
    }

    /// Why the file's parse failed, where it did.
    fn failed(&self) -> Option<&String> {
        match &self.chain {
            Some(Err(cause)) => Some(cause),
            _ => None,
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
    /// The file parsed, or tsconfck's `PARSE_FILE` message for one that
    /// cannot be read or is not JSON.
    fn read(file: &Path) -> Result<Raw, String> {
        let failed =
            |cause: &dyn std::fmt::Display| format!("parsing {} failed: {cause}", file.display());
        let text = std::fs::read_to_string(file).map_err(|e| failed(&e))?;
        let mut config = TsConfig::parse(false, file, file, text).map_err(|e| failed(&e))?;
        // tsconfck's defaults for a jsconfig.json.
        if file.file_name().is_some_and(|name| name == "jsconfig.json")
            && config.compiler_options.allow_js.is_none()
        {
            config.compiler_options.allow_js = Some(true);
        }
        let dir = file
            .parent()
            .ok_or_else(|| failed(&"the file has no directory"))?;
        Ok(Raw {
            file: file.to_path_buf(),
            dir: dir.to_path_buf(),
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
/// an option is the first config's in the chain that writes it. Where
/// tsconfck's parse fails (an unreadable file, an `extends` that does not
/// resolve, a cycle), its message. Every file read or looked for goes on
/// `touched`.
fn extends_chain(
    file: &Path,
    packages: &Resolver,
    touched: &mut HashSet<PathBuf>,
) -> Result<Vec<Raw>, String> {
    fn push(
        file: &Path,
        packages: &Resolver,
        chain: &mut Vec<Raw>,
        branch: &mut Vec<PathBuf>,
        touched: &mut HashSet<PathBuf>,
    ) -> Result<(), String> {
        if branch.iter().any(|f| f == file) {
            let circle: Vec<String> = branch
                .iter()
                .chain(std::iter::once(&file.to_path_buf()))
                .map(|f| f.display().to_string())
                .collect();
            return Err(format!(
                "Circular dependency in \"extends\": {}",
                circle.join(" -> ")
            ));
        }
        touched.insert(file.to_path_buf());
        let raw = Raw::read(file)?;
        let bases = raw
            .extends()
            .iter()
            .map(|specifier| {
                resolve_extends(specifier, &raw.file, packages, touched).ok_or_else(|| {
                    format!(
                        "failed to resolve \"extends\":\"{specifier}\" in {}",
                        raw.file.display()
                    )
                })
            })
            .collect::<Result<Vec<PathBuf>, String>>()?;
        chain.push(raw);
        branch.push(file.to_path_buf());
        let outcome = bases
            .iter()
            .try_for_each(|base| push(base, packages, chain, branch, touched));
        branch.pop();
        outcome
    }
    let mut chain = Vec::new();
    push(file, packages, &mut chain, &mut Vec::new(), touched).map(|()| chain)
}

/// tsconfck's `resolveExtends`: Node's `require.resolve` of the specifier
/// from the config (a relative path as is or with `.json`; a package's file
/// through `packages`), then `<package>/tsconfig.json`. A relative path's
/// candidates go on `touched` whether they are there or not: the base a
/// config waits for may be created later.
fn resolve_extends(
    specifier: &str,
    from: &Path,
    packages: &Resolver,
    touched: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    let dir = from.parent()?;
    let specifier = if specifier == "." || specifier == ".." {
        format!("{specifier}/tsconfig.json")
    } else {
        specifier.to_string()
    };
    if specifier.starts_with('.') || specifier.starts_with('/') {
        let candidate = dir.normalize_with(&specifier);
        touched.insert(candidate.clone());
        if candidate.is_file() {
            return Some(candidate);
        }
        let with_json = PathBuf::from(format!("{}.json", candidate.display()));
        touched.insert(with_json.clone());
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
    /// The project maps nothing: the plugin's `notFound`.
    NotFound,
    /// The project maps to a declaration file, which is no answer: the
    /// next project's turn.
    Declaration,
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
/// without one), and its targets, absolute, each as the pieces between its
/// `*`s (split once here, not per import), a `*` standing for a match.
struct Mapping {
    parts: Vec<String>,
    targets: Vec<Vec<String>>,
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
                    .map(|target| {
                        anchor_at(&paths_root, child, target)
                            .to_string_lossy()
                            .split('*')
                            .map(str::to_string)
                            .collect()
                    })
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

    /// The project's answer for `id` from an importer it applies to
    /// ([`Self::applies_to`]).
    fn map(&self, id: &str, resolve: &dyn Fn(&Path) -> Option<PathBuf>) -> Mapped {
        let found = self
            .by_paths(id, resolve)
            .or_else(|| self.by_base_url(id, resolve));
        match found {
            Some(file) if is_declaration(&file) => Mapped::Declaration,
            Some(file) => Mapped::File(file),
            None => Mapped::NotFound,
        }
    }

    /// The plugin's importer filter (its extension) and the config's
    /// `include` and `exclude`.
    fn applies_to(&self, importer: &Path) -> bool {
        if !extension_supported(importer, self.any_module) {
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
            Cow::Owned(format!("./{relative}"))
        };
        let matches = |globs: &[regress::Regex]| globs.iter().any(|glob| glob.find(&id).is_some());
        matches(include) && !matches(exclude)
    }

    fn by_paths(&self, id: &str, resolve: &dyn Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
        // One list of captures for every key tried.
        let mut captures = Vec::new();
        self.mappings.iter().find_map(|mapping| {
            captures.clear();
            if !mapping.matches(id, &mut captures) {
                return None;
            }
            mapping.targets.iter().find_map(|pieces| {
                // Each `*` of the target takes the match in turn, the last
                // match every `*` past them (the whole id for a key
                // without a `*`).
                let mut candidate =
                    String::with_capacity(id.len() + pieces.iter().map(String::len).sum::<usize>());
                for (i, piece) in pieces.iter().enumerate() {
                    if i > 0 {
                        let filled = captures.get(i - 1).or_else(|| captures.last());
                        candidate.push_str(filled.map_or(id, |capture| capture));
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
    /// Whether the key matches `id`, as the plugin's `^key$` with each `*`
    /// a greedy `(.+)` matches, the texts the `*`s stand for pushed on
    /// `captures` (none for a key without one; nothing on a miss).
    fn matches<'a>(&self, id: &'a str, captures: &mut Vec<&'a str>) -> bool {
        let [first, stars @ ..] = self.parts.as_slice() else {
            return false;
        };
        if stars.is_empty() {
            return id == first;
        }
        let Some(rest) = id.strip_prefix(first.as_str()) else {
            return false;
        };
        greedy(rest, stars, captures)
    }
}

/// The plugin's importer filter: a TypeScript file, or any module's under
/// `any_module` (the project's `allowJs` or jsconfig; for the discovery,
/// whether any project has it).
fn extension_supported(importer: &Path, any_module: bool) -> bool {
    let Some(name) = importer.file_name().map(std::ffi::OsStr::to_string_lossy) else {
        return false;
    };
    let typescript = [".ts", ".tsx", ".mts", ".cts"];
    let any = [
        ".js", ".jsx", ".mjs", ".cjs", ".astro", ".mdx", ".svelte", ".vue",
    ];
    typescript.iter().any(|ext| name.ends_with(ext))
        || (any_module && any.iter().any(|ext| name.ends_with(ext)))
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
        None if entry.is_absolute() => relative_posix(&child.dir, &entry.normalize()).into_owned(),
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
fn relative_posix<'a>(from: &Path, to: &'a Path) -> Cow<'a, str> {
    // The common case, `to` under `from` (an importer under its config's
    // directory): the rest of `to` as written, where that is the posix
    // form already (plain names, one `/` between each).
    if let Ok(rest) = to.strip_prefix(from) {
        if std::path::MAIN_SEPARATOR == '/' {
            if let Some(text) = rest.to_str() {
                let mut names = 0;
                let mut plain = true;
                for component in rest.components() {
                    match component {
                        Component::Normal(name) => names += name.len(),
                        _ => plain = false,
                    }
                }
                let separators = rest.components().count().saturating_sub(1);
                if plain && names + separators == text.len() {
                    return Cow::Borrowed(text);
                }
            }
        }
    }
    fn names(path: &Path) -> Vec<Cow<'_, str>> {
        path.components()
            .filter_map(|c| match c {
                Component::Normal(name) => Some(name.to_string_lossy()),
                _ => None,
            })
            .collect()
    }
    let from = names(from);
    let to = names(to);
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out: Vec<&str> = std::iter::repeat_n("..", from.len() - common).collect();
    out.extend(to[common..].iter().map(Cow::as_ref));
    Cow::Owned(out.join("/"))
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

    // `path.relative` in posix form: the importer's path under the config's
    // directory borrowed as written, any other pair walked; the same text
    // either way.
    #[test]
    fn relative_posix_borrows_the_path_under_the_directory() {
        for (from, to, relative, borrowed) in [
            ("/w/app", "/w/app/src/m.ts", "src/m.ts", true),
            ("/w/app", "/w/app", "", true),
            ("/w/app/src", "/w/app/m.ts", "../m.ts", false),
            ("/w/app", "/w/lib/x.ts", "../lib/x.ts", false),
            ("/w/app", "/w/app/src/../m.ts", "src/m.ts", false),
            ("/w/app", "/w/app/src//m.ts", "src/m.ts", false),
        ] {
            let got = relative_posix(Path::new(from), Path::new(to));
            assert_eq!(got, relative, "relative({from}, {to})");
            assert_eq!(
                matches!(got, Cow::Borrowed(_)),
                borrowed,
                "relative({from}, {to}) borrowed"
            );
        }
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

    // tsconfck's parse of a solution fails on a missing reference every
    // time: a second load of the file as a project, when the references
    // are no longer due, is no project either, and the failure is on
    // record once.
    #[test]
    fn a_config_whose_reference_failed_stays_no_project_on_a_second_load() {
        let (_tmp, root) = tree(&[(
            "tsconfig.json",
            concat!(
                r#"{ "references": [{ "path": "./missing.json" }], "#,
                r#""compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#
            ),
        )]);
        let packages = Resolver::new(oxc_resolver::ResolveOptions::default());
        let file = root.join("tsconfig.json");
        let mut discovered = Discovered::default();
        let mut loaded = HashMap::new();
        let first = discovered.load_project(&file, true, &packages, &mut loaded);
        let cause = first.expect("the missing reference fails the solution");
        assert_eq!(
            discovered.load_project(&file, true, &packages, &mut loaded),
            Some(cause),
            "and keeps failing it"
        );
        assert!(discovered.by_dir.is_empty(), "never a project");
        assert_eq!(discovered.failures.len(), 1, "{:?}", discovered.failures);
    }

    // A discovery reads each config once: a reference parsed for its
    // solution serves its own turn as a project, even once the file is
    // gone from disk.
    #[test]
    fn a_reference_is_parsed_once_for_its_solution_and_its_own_turn() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./app" }] }"#,
            ),
            (
                "app/tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
        ]);
        let packages = Resolver::new(oxc_resolver::ResolveOptions::default());
        let app = root.join("app/tsconfig.json");
        let mut discovered = Discovered::default();
        let mut loaded = HashMap::new();
        assert_eq!(
            discovered.load_project(&root.join("tsconfig.json"), true, &packages, &mut loaded),
            None
        );
        assert_eq!(
            discovered.by_dir[&root.join("app")].len(),
            1,
            "the reference is filed under its directory"
        );
        std::fs::remove_file(&app).unwrap();
        assert_eq!(
            discovered.load_project(&app, true, &packages, &mut loaded),
            None,
            "its own turn reads nothing"
        );
        assert!(discovered.failures.is_empty(), "{:?}", discovered.failures);
        assert_eq!(discovered.by_dir[&root.join("app")].len(), 1, "filed once");
    }

    // A dev session resolves an importer's imports again after every edit
    // of it: its projects are filed once, however often it asks, and the
    // discovery a tsconfig change drops takes what it filed with it.
    #[test]
    fn an_importers_projects_are_filed_once_however_often_it_asks() {
        let (_tmp, root) = tree(&[
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            ("src/a.ts", ""),
        ]);
        let packages = Resolver::new(oxc_resolver::ResolveOptions::default());
        let stand_in = StandIn::shared(&root, None);
        let importer = root.join("src/a.ts");
        let discovered = stand_in.discovered(&packages);
        for _ in 0..1000 {
            let projects = discovered.projects_for(&importer);
            assert_eq!(projects.map(|projects| projects.len()), Some(1));
        }
        assert_eq!(
            discovered.importers.read().unwrap().len(),
            1,
            "one entry for the importer"
        );
        stand_in.clear();
        let fresh = stand_in.discovered(&packages);
        assert!(
            !Arc::ptr_eq(&discovered, &fresh),
            "a clear drops the discovery"
        );
        assert!(
            fresh.importers.read().unwrap().is_empty(),
            "with nothing filed"
        );
    }
}
