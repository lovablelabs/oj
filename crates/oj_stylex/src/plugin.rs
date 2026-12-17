//! `@stylexjs/unplugin`'s Vite plugin over the native compiler: its option
//! split, its transform gate, its per-module rule store and stylesheet, and its
//! dev endpoints. oj claims the plugin by name and runs this in its place.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use memchr::memmem::{self, Finder};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Program, Statement};
use serde_json::{Map, Value, json};

use crate::api::{
    FileContext, MapMode, SourceCompileResult, SourceMappings, transform_parsed_source,
    transform_program, transform_source_in_with_map, transform_source_with_mappings,
};
use crate::assemble::{AssembleConfig, RuleRegistry};
use crate::errors::{ErrorCode, StylexError};
use crate::fxhash::{FxBuildHasher, FxHashMap, FxHashSet};
use crate::jsrt::lit_text;
use crate::module_resolution::MemoFs;
use crate::options::{CompilerOptions, ResolvedOptions};
use crate::rules::StylexRule;

pub const PLUGIN_NAME: &str = "@stylexjs/unplugin";
/// The dev stylesheet, served whole on every request.
pub const DEV_CSS_PATH: &str = "/virtual:stylex.css";
/// The `devMode: 'full'` runtime as a plain script.
pub const DEV_RUNTIME_PATH: &str = "/virtual:stylex.js";
pub const RUNTIME_ID: &str = "virtual:stylex:runtime";
pub const CSS_ONLY_ID: &str = "virtual:stylex:css-only";
/// The HMR event the runtimes refetch the stylesheet on.
pub const CSS_UPDATE_EVENT: &str = "stylex:css-update";

pub const RUNTIME_JS: &str = include_str!("assets/runtime.js");
pub const CSS_ONLY_JS: &str = include_str!("assets/css-only.js");
pub const DEV_RUNTIME_JS: &str = include_str!("assets/dev-runtime.js");

/// The sources the transform gate reads whatever `importSources` lists.
const BUILT_IN_IMPORT_SOURCES: [&str; 2] = ["stylex", "@stylexjs/stylex"];

/// Options the plugin consumes itself; the rest go to the compiler.
const PLUGIN_KEYS: &[&str] = &[
    "dev",
    "unstable_moduleResolution",
    "babelConfig",
    "importSources",
    "useCSSLayers",
    "lightningcssOptions",
    "cssInjectionTarget",
    "externalPackages",
    "devPersistToDisk",
    "devMode",
    "treeshakeCompensation",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevMode {
    /// Inject the stylesheet link and runtime into served HTML.
    Full,
    /// Serve the stylesheet; the app imports `virtual:stylex:css-only`.
    CssOnly,
    /// No dev endpoints, and no transform under `serve`.
    Off,
    /// Any other value: the plugin still compiles and serves its stylesheet,
    /// but injects nothing and serves neither runtime.
    Other,
}

pub struct StylexPlugin {
    options: ResolvedOptions,
    assemble: AssembleConfig,
    dev_mode: DevMode,
    lightningcss_options: Value,
    gate: ImportGate,
    root: PathBuf,
    fs: MemoFs,
    store: RwLock<RuleStore>,
    recorded: EverRecorded,
    /// Bumped, under the store's write lock, by every change to it.
    generation: AtomicU64,
    assembly: Mutex<Assembly>,
    fingerprint: String,
    on_change: RwLock<Option<ChangeListener>>,
    warnings: Vec<String>,
}

/// Called after a recorded module changed the stylesheet.
pub type ChangeListener = Arc<dyn Fn() + Send + Sync>;

/// Every recorded module's rules, by module id. Recording a module takes
/// this lock alone, and only to write when its rules changed: a served
/// module never waits on a stylesheet being assembled.
#[derive(Default)]
struct RuleStore {
    modules: FxHashMap<Box<str>, Arc<[StylexRule]>>,
    /// The modules whose rules changed since the registry last caught up.
    unsynced: FxHashSet<Box<str>>,
}

/// The ids rules were ever recorded under, as a Bloom filter: most modules a
/// dev server hands out have no StyleX and never had any, and learn here,
/// from two atomic reads and no lock, that the store holds nothing of
/// theirs. Ids are never taken out: a wrong "maybe" only costs the store's
/// read lock.
///
/// The bits are set under the store's write lock, before the module they
/// stand for goes in. Whatever orders a later call after that record (the
/// lock, or the hand-off between the threads that serve the module) orders
/// it after the bits too, and a call nothing orders after the record may as
/// well have come before it: the bits take no ordering of their own.
struct EverRecorded {
    bits: Box<[AtomicU64]>,
}

impl EverRecorded {
    /// 8 KiB: one "maybe" in a thousand for a module without rules next to
    /// a thousand modules with them.
    const BITS: usize = 1 << 16;

    fn new() -> Self {
        Self {
            bits: (0..Self::BITS / 64).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    fn slots(id: &str) -> [(usize, u64); 2] {
        use std::hash::BuildHasher;
        let hash = FxBuildHasher::default().hash_one(id);
        [hash, hash.wrapping_mul(0x9E37_79B9_7F4A_7C15)].map(|hash| {
            // The multiply-xor hash's high bits are its well-mixed ones.
            let bit = (hash >> 48) as usize % Self::BITS;
            (bit / 64, 1 << (bit % 64))
        })
    }

    fn insert(&self, id: &str) {
        for (word, bit) in Self::slots(id) {
            self.bits[word].fetch_or(bit, Ordering::Relaxed);
        }
    }

    /// False only for an id [`Self::insert`] never saw.
    fn may_contain(&self, id: &str) -> bool {
        Self::slots(id)
            .iter()
            .all(|(word, bit)| self.bits[*word].load(Ordering::Relaxed) & bit != 0)
    }
}

/// What assembles the stylesheet: the registry, and the store generation it
/// holds. It catches up with the store when a sheet is asked for.
#[derive(Default)]
struct Assembly {
    registry: RuleRegistry,
    synced: u64,
}

impl std::fmt::Debug for StylexPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StylexPlugin")
            .field("dev_mode", &self.dev_mode)
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

/// One string-level transform: the compiled code and its map, or `None` when
/// the module has no StyleX to compile.
pub struct SourceOutput {
    pub code: String,
    pub map: Option<String>,
    pub rules: Vec<StylexRule>,
}

/// [`SourceOutput`] with the map as the positions it would serialize.
pub struct MappedOutput {
    pub code: String,
    pub mappings: Option<SourceMappings>,
    pub rules: Vec<StylexRule>,
}

impl MappedOutput {
    fn from_compile(
        out: Result<Option<(SourceCompileResult, Option<SourceMappings>)>, StylexError>,
    ) -> Result<Option<Self>, String> {
        let out = out.map_err(|e| format!("{PLUGIN_NAME}: {e}"))?;
        Ok(out
            .filter(|(result, _)| result.modified)
            .map(|(result, mappings)| Self {
                code: result.code,
                mappings,
                rules: result.rules,
            }))
    }
}

impl StylexPlugin {
    /// `user`: the object given to `stylex.vite(...)`. `node_env_dev`: whether
    /// `NODE_ENV` was `development` when the config loaded, the plugin's `dev`
    /// default. `live_fs`: check what each compile reads of the filesystem
    /// against the disk (dev) instead of freezing it for the process (build).
    pub fn new(
        user: &Value,
        root: &Path,
        node_env_dev: bool,
        live_fs: bool,
    ) -> Result<Self, String> {
        let empty = Map::new();
        let user = match user {
            Value::Object(map) => map,
            Value::Null => &empty,
            other => {
                return Err(format!(
                    "{PLUGIN_NAME} options must be an object, got {other}"
                ));
            }
        };
        let dev_mode = match user.get("devMode").and_then(Value::as_str) {
            None | Some("full") => DevMode::Full,
            Some("css-only") => DevMode::CssOnly,
            Some("off") => DevMode::Off,
            Some(_) => DevMode::Other,
        };
        let import_sources = user
            .get("importSources")
            .cloned()
            .unwrap_or_else(|| json!(BUILT_IN_IMPORT_SOURCES));
        // The gate reads the built-in sources next to the listed ones (the
        // compiler does too), so a module on `@stylexjs/stylex` compiles
        // under a config that lists only its own source.
        let mut gate_sources = BUILT_IN_IMPORT_SOURCES.map(String::from).to_vec();
        for source in source_names(&import_sources) {
            if !gate_sources.contains(&source) {
                gate_sources.push(source);
            }
        }
        let mut compiler: Map<String, Value> = user
            .iter()
            .filter(|(k, _)| !PLUGIN_KEYS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        compiler.insert("importSources".into(), import_sources.clone());
        compiler.insert(
            "treeshakeCompensation".into(),
            user.get("treeshakeCompensation")
                .cloned()
                .unwrap_or(Value::Bool(true)),
        );
        compiler.insert(
            "dev".into(),
            user.get("dev")
                .cloned()
                .unwrap_or(Value::Bool(node_env_dev)),
        );
        compiler.insert(
            "unstable_moduleResolution".into(),
            user.get("unstable_moduleResolution")
                .cloned()
                .unwrap_or_else(
                    || json!({ "type": "commonJS", "rootDir": root.to_string_lossy() }),
                ),
        );
        // The babel plugin's setOptions reads the keys it knows, so an unknown
        // one is ignored, and a known one of the wrong type is logged and
        // left at its default (logAndDefault).
        let mut warnings = Vec::new();
        compiler.retain(|key, value| {
            let one = Value::Object(Map::from_iter([(key.clone(), value.clone())]));
            match CompilerOptions::from_json(&one).and_then(|o| o.resolve()) {
                Ok(_) => true,
                Err(e) if e.code == ErrorCode::UnknownOption => false,
                Err(e) => {
                    warnings.push(format!("[@stylexjs/babel-plugin] {}", e.message));
                    false
                }
            }
        });
        let compiler = Value::Object(compiler);
        let options = CompilerOptions::from_json(&compiler)
            .and_then(|o| o.resolve())
            .map_err(|e| format!("{PLUGIN_NAME}: {e}"))?;
        let mut sheet = Map::new();
        sheet.insert(
            "useLayers".into(),
            user.get("useCSSLayers")
                .cloned()
                .unwrap_or(Value::Bool(false)),
        );
        if let Some(v) = user.get("enableLTRRTLComments") {
            sheet.insert("enableLTRRTLComments".into(), v.clone());
        }
        let assemble = AssembleConfig::from_json(&Value::Object(sheet))
            .map_err(|e| format!("{PLUGIN_NAME}: {e}"))?;
        let fingerprint = blake3::hash(
            format!(
                "{}:{}:{compiler}",
                crate::cache::compiler_fingerprint(),
                options.cache_repr
            )
            .as_bytes(),
        )
        .to_hex()[..16]
            .to_string();
        Ok(Self {
            lightningcss_options: user
                .get("lightningcssOptions")
                .cloned()
                .unwrap_or(Value::Null),
            gate: ImportGate::new(&gate_sources),
            options,
            assemble,
            dev_mode,
            root: root.to_path_buf(),
            fs: if live_fs {
                MemoFs::live()
            } else {
                MemoFs::snapshot()
            },
            store: RwLock::default(),
            recorded: EverRecorded::new(),
            generation: AtomicU64::new(0),
            assembly: Mutex::default(),
            fingerprint,
            on_change: RwLock::new(None),
            warnings,
        })
    }

    pub fn dev_mode(&self) -> DevMode {
        self.dev_mode
    }

    /// What the option checks logged: values of the wrong type, left at
    /// their defaults.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// `lightningcssOptions`, spread into the stylesheet's lightningcss pass.
    pub fn lightningcss_options(&self) -> &Value {
        &self.lightningcss_options
    }

    /// The plugin's `load` for its virtual runtimes in the current dev mode
    /// (matched as it matches them, by `includes`).
    pub fn virtual_module(&self, id: &str) -> Option<&'static str> {
        match self.dev_mode {
            DevMode::Full if id.contains(RUNTIME_ID) => Some(RUNTIME_JS),
            DevMode::CssOnly if id.contains(CSS_ONLY_ID) => Some(CSS_ONLY_JS),
            _ => None,
        }
    }

    /// Changes whenever compiled output could: the compiler and its options.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The plugin's `transformInclude` and `shouldHandle`: a JS-like id whose
    /// code imports one of the import sources (the built-in ones included).
    pub fn handles(&self, id: &str, code: &str) -> bool {
        is_js_like(id) && self.gate.imported_by(code)
    }

    /// The transform's answer for a module [`Self::handles`] passes over:
    /// the rules an earlier version of it recorded under `id` leave the
    /// sheet, so an edit that drops a module's StyleX imports drops its
    /// styles (the plugin's `clearCollectedRulesForId`). Whether the sheet
    /// changed.
    pub fn clear_module_rules(&self, id: &str) -> bool {
        self.recorded.may_contain(id) && is_js_like(id) && self.record_module_rules(id, &[])
    }

    /// Compiles `program` (the parse of `source`) in place; the module's rules.
    pub fn transform_program<'a>(
        &self,
        allocator: &'a Allocator,
        program: &mut Program<'a>,
        file: &Path,
        source: &str,
    ) -> Result<Vec<StylexRule>, String> {
        let ctx = self.context(file, source);
        transform_program(allocator, program, &ctx, &self.options, &self.fs.session())
            .map(|out| out.rules)
            .map_err(|e| format!("{PLUGIN_NAME}: {e}"))
    }

    /// Whether compiling `program` (the parse of `source`) may leave it a
    /// value import of a specifier `flagged` holds for where `program` binds
    /// no value of it: the runtime injection's module, which the compile of
    /// a module with rules imports, or an import source, which an `sx` prop
    /// reads through a namespace import (one the compile adds, or one of
    /// the module's that bound a type alone). Any other import the compile
    /// writes repeats one of `program`'s whose binding it read
    /// (`treeshakeCompensation`), or names a relative path
    /// (`rewriteAliases`).
    pub fn may_add_import(
        &self,
        program: &Program<'_>,
        source: &str,
        flagged: &dyn Fn(&str) -> bool,
    ) -> bool {
        let options = &self.options;
        if options
            .runtime_injection
            .as_ref()
            .is_some_and(|injection| flagged(&injection.from))
        {
            return true;
        }
        // An `sx` attribute's name is a JSX identifier: written as it reads.
        let Some(sx) = options.sx_prop_name.as_deref() else {
            return false;
        };
        if memmem::find(source.as_bytes(), sx.as_bytes()).is_none() {
            return false;
        }
        let mut imported = program
            .body
            .iter()
            .filter_map(|statement| match statement {
                Statement::ImportDeclaration(decl) => Some(lit_text(decl.source.value)),
                _ => None,
            })
            .filter(|specifier| options.is_import_source(specifier))
            .peekable();
        if imported.peek().is_none() {
            // The source the namespace import names in a module that
            // imports none.
            return options
                .import_source_at(2)
                .or_else(|| options.import_source_at(0))
                .is_some_and(flagged);
        }
        imported.any(|specifier| flagged(&specifier))
    }

    /// [`Self::transform_program`] answering as the string-level transform
    /// does: `None` when the module has no StyleX to compile.
    pub fn compile_program<'a>(
        &self,
        allocator: &'a Allocator,
        program: &mut Program<'a>,
        file: &Path,
        source: &str,
    ) -> Result<Option<Vec<StylexRule>>, String> {
        let ctx = self.context(file, source);
        transform_program(allocator, program, &ctx, &self.options, &self.fs.session())
            .map(|out| out.modified.then_some(out.rules))
            .map_err(|e| format!("{PLUGIN_NAME}: {e}"))
    }

    /// The string-level transform bundlers run.
    pub fn transform_source(
        &self,
        file: &Path,
        source: &str,
    ) -> Result<Option<SourceOutput>, String> {
        let ctx = self.context(file, source);
        let allocator = Allocator::default();
        let out = transform_source_in_with_map(
            &allocator,
            &ctx,
            &self.options,
            &self.fs.session(),
            MapMode::WithContent,
        )
        .map_err(|e| format!("{PLUGIN_NAME}: {e}"))?;
        Ok(out.filter(|o| o.modified).map(|o| SourceOutput {
            code: o.code,
            map: o.map,
            rules: o.rules,
        }))
    }

    /// [`Self::transform_source`] with its positions left unserialized, and
    /// only when `want_mappings`: what a compile that folds them into its own
    /// map, or serves none, asks for.
    pub fn transform_source_mapped(
        &self,
        file: &Path,
        source: &str,
        want_mappings: bool,
    ) -> Result<Option<MappedOutput>, String> {
        let ctx = self.context(file, source);
        let allocator = Allocator::default();
        let out = transform_source_with_mappings(
            &allocator,
            &ctx,
            &self.options,
            &self.fs.session(),
            want_mappings,
        );
        MappedOutput::from_compile(out)
    }

    /// [`Self::transform_source_mapped`] over the caller's parse of `source`
    /// (as TSX, the grammar this plugin reads every module in).
    pub fn transform_parsed(
        &self,
        program: &Program<'_>,
        file: &Path,
        source: &str,
        want_mappings: bool,
    ) -> Result<Option<MappedOutput>, String> {
        let ctx = self.context(file, source);
        let out = transform_parsed_source(
            program,
            &ctx,
            &self.options,
            &self.fs.session(),
            want_mappings,
        );
        MappedOutput::from_compile(out)
    }

    /// Records a module's rules (none removes it); whether the sheet changed.
    pub fn set_module_rules(&self, id: &str, rules: Vec<StylexRule>) -> bool {
        self.collects_rules() && !self.holds(id, &rules) && self.replace(id, rules.into())
    }

    /// [`Self::set_module_rules`] for rules the caller keeps (a cached
    /// module's, recorded again each time it is served): cloned only when
    /// they differ from what the module recorded last.
    pub fn record_module_rules(&self, id: &str, rules: &[StylexRule]) -> bool {
        self.collects_rules() && !self.holds(id, rules) && self.replace(id, rules.into())
    }

    /// With runtime injection the modules insert their own styles, and the
    /// plugin keeps no rules (so serves and emits no sheet).
    fn collects_rules(&self) -> bool {
        self.options.runtime_injection.is_none()
    }

    /// Whether `id` is recorded with exactly `rules` (with none: is not
    /// recorded), which is all there is to recording most served modules.
    fn holds(&self, id: &str, rules: &[StylexRule]) -> bool {
        if rules.is_empty() && !self.recorded.may_contain(id) {
            return true;
        }
        self.store.read().unwrap().holds(id, rules)
    }

    fn replace(&self, id: &str, rules: Arc<[StylexRule]>) -> bool {
        {
            let mut store = self.store.write().unwrap();
            // Another thread may have recorded the same rules since `holds`.
            if store.holds(id, &rules) {
                return false;
            }
            if rules.is_empty() {
                store.modules.remove(id);
            } else {
                // Before the store has the module: a "no" from the filter
                // then always means the store holds nothing under `id`.
                self.recorded.insert(id);
                store.modules.insert(id.into(), rules);
            }
            store.unsynced.insert(id.into());
            self.generation.fetch_add(1, Ordering::Release);
        }
        let listener = self.on_change.read().unwrap().clone();
        if let Some(listener) = listener {
            listener();
        }
        true
    }

    /// Every recorded module's rules, by module id in path order: what a
    /// cache that skips the transform must restore with
    /// [`Self::set_module_rules`].
    pub fn module_rules(&self) -> Vec<(String, Vec<StylexRule>)> {
        let mut modules: Vec<(String, Vec<StylexRule>)> = self
            .store
            .read()
            .unwrap()
            .modules
            .iter()
            .map(|(id, rules)| (id.to_string(), rules.to_vec()))
            .collect();
        modules.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        modules
    }

    /// Replaces the listener told about every stylesheet change.
    pub fn set_change_listener(&self, listener: ChangeListener) {
        *self.on_change.write().unwrap() = Some(listener);
    }

    /// Bumped by every change to a module's recorded rules; the sheet may
    /// still assemble the same.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// `processStylexRules` over every recorded module, or `None` with none.
    pub fn stylesheet(&self) -> Result<Option<Arc<str>>, String> {
        let mut assembly = self.assembly();
        self.sync(&mut assembly);
        let registry = &mut assembly.registry;
        if registry.file_count() == 0 {
            return Ok(None);
        }
        registry
            .emit(&self.assemble)
            .map(Some)
            .map_err(|e| format!("{PLUGIN_NAME}: {e}"))
    }

    /// The assembly, locked. One a panic left mid-way (a sync that took the
    /// store's changes and applied some, a registry part-way through a
    /// sheet) is started over from the store, which holds every module's
    /// rules whatever became of the registry: the panic costs the sheet
    /// that was being assembled, and no later one.
    fn assembly(&self) -> MutexGuard<'_, Assembly> {
        self.assembly.lock().unwrap_or_else(|poisoned| {
            let mut assembly = poisoned.into_inner();
            self.reassemble(&mut assembly);
            // Past the reload: a panic in it leaves the next call to start
            // over again.
            self.assembly.clear_poison();
            assembly
        })
    }

    /// Replaces `assembly` with a new one holding every module in the store.
    /// [`Self::sync`] hands over only what changed since the last one, which
    /// is not enough for a registry that may have lost what came before.
    fn reassemble(&self, assembly: &mut Assembly) {
        *assembly = Assembly::default();
        let modules: Vec<_> = {
            let mut store = self.store.write().unwrap();
            assembly.synced = self.generation();
            store.unsynced.clear();
            store
                .modules
                .iter()
                .map(|(id, rules)| (id.clone(), Arc::clone(rules)))
                .collect()
        };
        for (id, rules) in modules {
            assembly.registry.set_file_rules(&id, rules.to_vec());
        }
    }

    /// Hands the registry the modules recorded since it last caught up. The
    /// store is held only to list them, not while the sheet is assembled.
    fn sync(&self, assembly: &mut Assembly) {
        if assembly.synced == self.generation() {
            return;
        }
        let changed: Vec<_> = {
            let mut store = self.store.write().unwrap();
            assembly.synced = self.generation();
            std::mem::take(&mut store.unsynced)
                .into_iter()
                .map(|id| {
                    let rules = store.modules.get(&id).cloned();
                    (id, rules)
                })
                .collect()
        };
        for (id, rules) in changed {
            match rules {
                Some(rules) => assembly.registry.set_file_rules(&id, rules.to_vec()),
                None => {
                    assembly.registry.remove_file(&id);
                }
            }
        }
    }

    fn context<'s>(&'s self, file: &'s Path, source: &'s str) -> FileContext<'s> {
        FileContext {
            filename: file,
            source_text: source,
            cwd: &self.root,
        }
    }
}

impl RuleStore {
    fn holds(&self, id: &str, rules: &[StylexRule]) -> bool {
        match self.modules.get(id) {
            Some(held) => same_rules(held, rules),
            None => rules.is_empty(),
        }
    }
}

/// `a == b`, with a priority equal to itself whatever its bits, and told
/// sooner for rules that share their strings: a module recorded again from a
/// cache hands back the rules it recorded.
fn same_rules(a: &[StylexRule], b: &[StylexRule]) -> bool {
    fn same(a: &Arc<str>, b: &Arc<str>) -> bool {
        Arc::ptr_eq(a, b) || a == b
    }
    fn same_or_none(a: &Option<Arc<str>>, b: &Option<Arc<str>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => same(a, b),
            (None, None) => true,
            _ => false,
        }
    }
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            // Every field, so a new one cannot be left out of the comparison.
            let StylexRule {
                class_name,
                ltr,
                rtl,
                const_key,
                const_val,
                priority,
            } = a;
            // By its bits: a NaN is the priority that was recorded, not a
            // change to record on every serve.
            priority.to_bits() == b.priority.to_bits()
                && same(class_name, &b.class_name)
                && same(ltr, &b.ltr)
                && same_or_none(rtl, &b.rtl)
                && same_or_none(const_key, &b.const_key)
                && *const_val == b.const_val
        })
}

/// The plugin's `config` hook list: the app's dependencies whose manifests
/// depend on an import source's package (or `@stylexjs/stylex`), plus
/// `externalPackages`. Vite keeps them out of dependency pre-bundling, so the
/// transform reaches their modules. Found from the package.json nearest
/// `root`, each dependency where Node's `require.resolve("<dep>/package.json")`
/// would find it.
pub fn dependency_packages(user: &Value, root: &Path) -> Vec<String> {
    let mut found: Vec<String> = user
        .get("externalPackages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let import_sources = user
        .get("importSources")
        .cloned()
        .unwrap_or_else(|| json!(BUILT_IN_IMPORT_SOURCES));
    let mut targets: Vec<String> = source_names(&import_sources)
        .iter()
        .filter_map(|s| package_of(s))
        .collect();
    targets.push("@stylexjs/stylex".to_string());
    let Some(app) = root.ancestors().find(|d| d.join("package.json").is_file()) else {
        return found;
    };
    let Some(manifest) = read_json(&app.join("package.json")) else {
        return found;
    };
    let mut deps: Vec<&str> = Vec::new();
    for field in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        for name in manifest
            .get(field)
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.keys())
        {
            if !deps.contains(&name.as_str()) {
                deps.push(name);
            }
        }
    }
    for dep in deps {
        let Some(dep_dir) = app
            .ancestors()
            .map(|d| d.join("node_modules").join(dep))
            .find(|d| d.join("package.json").is_file())
        else {
            continue;
        };
        let Some(dep_manifest) = read_json(&dep_dir.join("package.json")) else {
            continue;
        };
        if !exports_package_json(dep_manifest.get("exports"), &dep_dir) {
            continue;
        }
        let depends = ["dependencies", "peerDependencies", "optionalDependencies"]
            .iter()
            .any(|field| {
                dep_manifest
                    .get(*field)
                    .and_then(Value::as_object)
                    .is_some_and(|m| m.keys().any(|k| targets.contains(k)))
            });
        if depends && !found.iter().any(|f| f == dep) {
            found.push(dep.to_string());
        }
    }
    found
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The package a module specifier names (`@scope/name/sub` -> `@scope/name`);
/// none for a relative or absolute one.
fn package_of(source: &str) -> Option<String> {
    if source.is_empty() || source.starts_with('.') || source.starts_with('/') {
        return None;
    }
    let mut parts = source.split('/');
    let first = parts.next()?;
    if first.starts_with('@') {
        let name = parts.next().filter(|n| !n.is_empty())?;
        return Some(format!("{first}/{name}"));
    }
    Some(first.to_string())
}

/// Whether Node's `require.resolve("<pkg>/package.json")` gets past the
/// package's `exports`: no map, or a `./package.json` subpath (exact, or by a
/// `./*` / `./*.json` pattern) whose `require` target exists in `dir`.
fn exports_package_json(exports: Option<&Value>, dir: &Path) -> bool {
    let map = match exports {
        None | Some(Value::Null) => return true,
        Some(Value::Object(map)) if map.keys().any(|k| k.starts_with('.')) => map,
        // A string, an array or a conditions object maps "." alone.
        Some(_) => return false,
    };
    let (target, star) = if let Some(t) = map.get("./package.json") {
        (t, None)
    } else if let Some(t) = map.get("./*") {
        (t, Some("package.json"))
    } else if let Some(t) = map.get("./*.json") {
        (t, Some("package"))
    } else {
        return false;
    };
    require_target(target)
        .map(|t| match star {
            Some(sub) => t.replace('*', sub),
            None => t.to_string(),
        })
        .is_some_and(|t| dir.join(t.trim_start_matches("./")).is_file())
}

/// An exports target under `require`'s conditions (`require`, `node`,
/// `default`, in the map's order); `null` blocks.
fn require_target(target: &Value) -> Option<&str> {
    match target {
        Value::String(s) => Some(s),
        Value::Array(items) => items.iter().find_map(require_target),
        Value::Object(conditions) => conditions
            .iter()
            .filter(|(k, _)| matches!(k.as_str(), "require" | "node" | "default"))
            .find_map(|(_, v)| require_target(v)),
        _ => None,
    }
}

/// The plugin's `pickCssAssetFromRollupBundle` over the file names of the
/// stylesheets a build emits, in bundle order (Rolldown's: by file name): the
/// first `index.css`, bare or hashed, else the first `style.css`, else the
/// first sheet. `None` with no stylesheet. (A `cssInjectionTarget` function is
/// asked first, through the plugin host, by the Start build.)
pub fn pick_css_asset<S: AsRef<str>>(file_names: &[S]) -> Option<usize> {
    let named = |stem: &str| {
        file_names
            .iter()
            .position(|name| is_css_asset_named(name.as_ref(), stem))
    };
    named("index")
        .or_else(|| named("style"))
        .or((!file_names.is_empty()).then_some(0))
}

/// The plugin's `/(^|\/)<stem>(-[\w-]{8,})?\.css$/i` (`INDEX_CSS_RE`,
/// `STYLE_CSS_RE`): `<stem>.css` in any directory, with or without the hash
/// a bundler appends.
fn is_css_asset_named(file_name: &str, stem: &str) -> bool {
    let base = file_name.rsplit('/').next().unwrap_or(file_name).as_bytes();
    let Some(split) = base.len().checked_sub(4) else {
        return false;
    };
    let (base, extension) = base.split_at(split);
    if !extension.eq_ignore_ascii_case(b".css") {
        return false;
    }
    let Some((name, hash)) = base.split_at_checked(stem.len()) else {
        return false;
    };
    name.eq_ignore_ascii_case(stem.as_bytes())
        && match hash {
            [] => true,
            [b'-', hash @ ..] => {
                hash.len() >= 8
                    && hash
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            }
            _ => false,
        }
}

/// `importSources` entries as module names (`{ from, as }` keeps `from`).
fn source_names(sources: &Value) -> Vec<String> {
    sources
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| match s {
            Value::String(s) => Some(s.clone()),
            Value::Object(o) => o.get("from").and_then(Value::as_str).map(str::to_string),
            _ => None,
        })
        .collect()
}

/// The plugin's `/\.[cm]?[jt]sx?(\?|$)/`, anywhere in the id: a query can
/// carry the extension (`App.vue?vue&type=script&lang.ts`).
fn is_js_like(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.iter().enumerate().any(|(dot, &b)| {
        if b != b'.' {
            return false;
        }
        let mut at = dot + 1;
        if matches!(bytes.get(at), Some(b'c' | b'm')) {
            at += 1;
        }
        if !matches!(bytes.get(at), Some(b'j' | b't')) || bytes.get(at + 1) != Some(&b's') {
            return false;
        }
        at += 2;
        if bytes.get(at) == Some(&b'x') && matches!(bytes.get(at + 1), None | Some(b'?')) {
            return true;
        }
        matches!(bytes.get(at), None | Some(b'?'))
    })
}

/// The transform gate's import sources as searchers, built once per plugin.
struct ImportGate {
    /// The sources none of which contains another: code that mentions none
    /// of them imports no source at all, whatever the quotes around it.
    mentions: Vec<Finder<'static>>,
    /// Every source in either quote.
    quoted: Vec<Finder<'static>>,
}

impl ImportGate {
    fn new(sources: &[String]) -> Self {
        let searcher = |needle: &str| Finder::new(needle.as_bytes()).into_owned();
        let mentions = sources
            .iter()
            .filter(|source| {
                !sources
                    .iter()
                    .any(|other| other.len() < source.len() && source.contains(other.as_str()))
            })
            .map(|source| searcher(source))
            .collect();
        let quoted = sources
            .iter()
            .flat_map(|source| ['\'', '"'].map(|quote| format!("{quote}{source}{quote}")))
            .map(|needle| searcher(&needle))
            .collect();
        Self { mentions, quoted }
    }

    fn imported_by(&self, code: &str) -> bool {
        self.mentions
            .iter()
            .any(|source| source.find(code.as_bytes()).is_some())
            && self
                .quoted
                .iter()
                .any(|needle| imports_quoted(code, needle))
    }
}

/// The plugin's `containsStylexImport` for one quoted source: `from 's'`,
/// `import('s')`, `require('s')`, or a line-leading `import 's'`.
fn imports_quoted(code: &str, needle: &Finder<'_>) -> bool {
    let mut at = 0;
    while let Some(found) = needle.find(&code.as_bytes()[at..]) {
        let start = at + found;
        at = start + needle.needle().len();
        let before = code[..start].trim_end_matches([' ', '\t', '\n', '\r']);
        if before.ends_with("from") {
            return true;
        }
        if let Some(call) = before.strip_suffix('(') {
            let call = call.trim_end_matches([' ', '\t', '\n', '\r']);
            if call.ends_with("import") || call.ends_with("require") {
                return true;
            }
        }
        if let Some(stmt) = before.strip_suffix("import") {
            let line = stmt.rsplit('\n').next().unwrap_or(stmt);
            if line.trim().is_empty() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "import * as stylex from '@stylexjs/stylex';\n\
                       export const styles = stylex.create({ root: { color: 'red' } });\n";

    fn plugin(user: Value) -> StylexPlugin {
        StylexPlugin::new(&user, Path::new("/app"), false, false).unwrap()
    }

    #[test]
    fn gate_is_the_plugins_include_and_import_scan() {
        let p = plugin(json!({}));
        assert!(p.handles("/app/src/a.tsx", SRC));
        assert!(p.handles("/app/src/a.mts?v=1", SRC));
        assert!(!p.handles("/app/src/a.css", SRC));
        assert!(p.handles("/app/src/App.vue?vue&type=script&setup=true&lang.ts", SRC));
        assert!(!p.handles("/app/src/a.json", SRC));
        assert!(!p.handles("/app/src/a.tsv", SRC));
        assert!(p.handles("/a.js", "const s = await import ( \"stylex\" );"));
        assert!(p.handles("/a.js", "const s = require('stylex');"));
        assert!(p.handles("/a.js", "  import '@stylexjs/stylex';"));
        assert!(!p.handles("/a.js", "const s = '@stylexjs/stylex';"));
        assert!(!p.handles("/a.js", "<div sx={x} />"));
        let custom = plugin(json!({ "importSources": [{ "from": "my-sx", "as": "css" }] }));
        assert!(custom.handles("/a.ts", "import { css } from 'my-sx';"));
        assert!(!custom.handles("/a.ts", "import { css } from 'other-sx';"));
    }

    /// `containsStylexImport` as upstream writes it: one substring scan per
    /// quoted source, nothing prebuilt.
    fn imports_source(code: &str, source: &str) -> bool {
        for quote in ['\'', '"'] {
            let needle = format!("{quote}{source}{quote}");
            let mut at = 0;
            while let Some(found) = code[at..].find(&needle) {
                let start = at + found;
                at = start + needle.len();
                let before = code[..start].trim_end_matches([' ', '\t', '\n', '\r']);
                if before.ends_with("from") {
                    return true;
                }
                if let Some(call) = before.strip_suffix('(') {
                    let call = call.trim_end_matches([' ', '\t', '\n', '\r']);
                    if call.ends_with("import") || call.ends_with("require") {
                        return true;
                    }
                }
                if let Some(stmt) = before.strip_suffix("import") {
                    let line = stmt.rsplit('\n').next().unwrap_or(stmt);
                    if line.trim().is_empty() {
                        return true;
                    }
                }
            }
        }
        false
    }

    #[test]
    fn prebuilt_import_gate_matches_the_per_source_scan() {
        let source_sets: [&[&str]; 4] = [
            &["stylex", "@stylexjs/stylex"],
            &["stylex", "@stylexjs/stylex", "my-sx", "@acme/my-sx"],
            &["stylex", "@stylexjs/stylex", "x", "'"],
            &["stylex", "@stylexjs/stylex", "sty", "lex'x"],
        ];
        // Fragments that assemble into every quoted source and each import
        // shape around it, glued by a fixed-seed generator.
        let fragments = [
            "stylex",
            "@stylexjs/",
            "my-sx",
            "@acme/",
            "sty",
            "lex",
            "x",
            "'",
            "\"",
            "from",
            "import",
            "require",
            "(",
            " ",
            "\t",
            "\n",
            "a",
            ";",
            "é",
            "'stylex'",
            "\"my-sx\"",
            "from '",
            "import(\"",
            "require ('",
            "\nimport '",
        ];
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let gates: Vec<(Vec<String>, ImportGate)> = source_sets
            .iter()
            .map(|set| {
                let sources: Vec<String> = set.iter().map(|s| s.to_string()).collect();
                let gate = ImportGate::new(&sources);
                (sources, gate)
            })
            .collect();
        let (mut hits, mut misses) = (0, 0);
        for _ in 0..20_000 {
            let len = 1 + next() % 8;
            let code: String = (0..len)
                .map(|_| fragments[(next() % fragments.len() as u64) as usize])
                .collect();
            for (sources, gate) in &gates {
                let expected = sources.iter().any(|s| imports_source(&code, s));
                assert_eq!(
                    gate.imported_by(&code),
                    expected,
                    "{code:?} for {sources:?}"
                );
                if expected {
                    hits += 1;
                } else {
                    misses += 1;
                }
            }
        }
        assert!(hits > 100 && misses > 100, "{hits} {misses}");
    }

    // StyleX 0.19.2 (#1849): `importSources` adds to the built-in sources at
    // the gate instead of replacing them, so a module on `@stylexjs/stylex`
    // (a dependency's, say) still compiles under a custom source.
    #[test]
    fn custom_import_sources_keep_the_built_in_ones() {
        for sources in [
            json!([{ "from": "my-sx", "as": "css" }]),
            json!(["my-sx"]),
            json!([]),
        ] {
            let p = plugin(json!({ "importSources": sources }));
            assert!(p.handles("/a.ts", SRC), "{sources}");
            assert!(
                p.handles("/a.js", "const s = require('stylex');"),
                "{sources}"
            );
            let out = p
                .transform_source(Path::new("/app/src/a.ts"), SRC)
                .unwrap()
                .unwrap_or_else(|| panic!("{sources}: the built-in source compiles"));
            assert!(
                !out.code.contains("stylex.create"),
                "{sources}: {}",
                out.code
            );
            assert_eq!(&*out.rules[0].ltr, ".x1e2nbdu{color:red}", "{sources}");
        }
        let custom = plugin(json!({ "importSources": [{ "from": "my-sx", "as": "css" }] }));
        let out = custom
            .transform_source(
                Path::new("/app/src/b.ts"),
                "import { css } from 'my-sx';\nexport const s = css.create({ root: { color: 'red' } });\n",
            )
            .unwrap()
            .expect("the listed source compiles");
        assert_eq!(&*out.rules[0].ltr, ".x1e2nbdu{color:red}");
    }

    // StyleX 0.19.2 (#2016): the transform clears a module it passes over,
    // so a file that drops its StyleX imports drops its styles.
    #[test]
    fn a_module_that_drops_its_stylex_imports_leaves_the_sheet() {
        let p = plugin(json!({}));
        let rules = |file: &str, source: &str| {
            p.transform_source(Path::new(file), source)
                .unwrap()
                .unwrap()
                .rules
        };
        p.set_module_rules("/app/src/a.ts", rules("/app/src/a.ts", SRC));
        p.set_module_rules(
            "/app/src/b.ts?v=1",
            rules("/app/src/b.ts", &SRC.replace("red", "blue")),
        );
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&calls);
        p.set_change_listener(std::sync::Arc::new(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));

        let plain = "export const styles = { root: 'plain' };\n";
        assert!(!p.handles("/app/src/a.ts", plain));
        assert!(p.clear_module_rules("/app/src/a.ts"));
        assert_eq!(&*p.stylesheet().unwrap().unwrap(), ".xju2f9n{color:blue}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Nothing recorded, nothing to clear: no change, no notification.
        assert!(!p.clear_module_rules("/app/src/a.ts"));
        assert!(!p.clear_module_rules("/app/src/never.ts"));
        // The plugin's transform only sees JS-like ids.
        assert!(!p.clear_module_rules("/app/src/a.css"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Each query variant is a module of its own.
        assert!(!p.clear_module_rules("/app/src/b.ts"));
        assert!(p.clear_module_rules("/app/src/b.ts?v=1"));
        assert_eq!(p.stylesheet().unwrap(), None);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    // The dev server records a module's rules each time it serves it, from
    // a compile or from a cache: only rules that differ move the sheet.
    #[test]
    fn recording_a_modules_rules_again_changes_nothing() {
        let p = plugin(json!({}));
        let compile = |source: &str| {
            p.transform_source(Path::new("/app/src/a.ts"), source)
                .unwrap()
                .unwrap()
                .rules
        };
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        p.set_change_listener(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        let red = compile(SRC);
        assert!(p.record_module_rules("/app/src/a.ts", &red));
        assert!(!p.record_module_rules("/app/src/a.ts", &red));
        // Equal rules of another compile, sharing no string with the first.
        assert!(!p.record_module_rules("/app/src/a.ts", &compile(SRC)));
        assert!(!p.set_module_rules("/app/src/a.ts", compile(SRC)));
        // A module with no rules that never had any.
        assert!(!p.record_module_rules("/app/src/plain.ts", &[]));
        assert!(!p.set_module_rules("/app/src/plain.ts", Vec::new()));
        assert_eq!((p.generation(), calls.load(Ordering::SeqCst)), (1, 1));

        // A priority that is not a number is still the one recorded.
        let mut unordered = red.clone();
        unordered[0].priority = f64::NAN;
        assert!(p.record_module_rules("/app/src/nan.ts", &unordered));
        assert!(!p.record_module_rules("/app/src/nan.ts", &unordered));
        assert!(!p.set_module_rules("/app/src/nan.ts", unordered));
        assert!(p.record_module_rules("/app/src/nan.ts", &[]));
        assert_eq!((p.generation(), calls.load(Ordering::SeqCst)), (3, 3));

        let blue = compile(&SRC.replace("red", "blue"));
        assert!(p.record_module_rules("/app/src/a.ts", &blue));
        assert_eq!(&*p.stylesheet().unwrap().unwrap(), ".xju2f9n{color:blue}");
        assert!(p.record_module_rules("/app/src/a.ts", &[]));
        assert_eq!(p.stylesheet().unwrap(), None);
        assert_eq!((p.generation(), calls.load(Ordering::SeqCst)), (5, 5));
    }

    // A served module's rules reach the store while a sheet is assembled:
    // recording them, and reading the generation, wait on no stylesheet.
    #[test]
    fn recording_does_not_wait_on_the_stylesheet() {
        let p = Arc::new(plugin(json!({})));
        let rules = p
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap()
            .rules;
        assert!(p.record_module_rules("/app/src/a.ts", &rules));
        assert_eq!(&*p.stylesheet().unwrap().unwrap(), ".x1e2nbdu{color:red}");

        let assembling = p.assembly.lock().unwrap();
        let (done, recorded) = std::sync::mpsc::channel();
        let worker = std::thread::spawn({
            let p = Arc::clone(&p);
            move || {
                let unchanged = p.record_module_rules("/app/src/a.ts", &rules);
                let plain = p.clear_module_rules("/app/src/plain.ts");
                let added = p.record_module_rules("/app/src/b.ts", &rules);
                let removed = p.clear_module_rules("/app/src/a.ts");
                done.send((unchanged, plain, added, removed, p.generation()))
                    .unwrap();
            }
        });
        let recorded = recorded
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("recording waited on the stylesheet");
        assert_eq!(recorded, (false, false, true, true, 3));
        drop(assembling);
        worker.join().unwrap();

        // The next sheet has what was recorded meanwhile.
        assert_eq!(&*p.stylesheet().unwrap().unwrap(), ".x1e2nbdu{color:red}");
        let ids: Vec<String> = p.module_rules().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["/app/src/b.ts"]);
    }

    #[test]
    fn module_rules_come_in_path_order() {
        let p = plugin(json!({}));
        let rules = p
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap()
            .rules;
        for id in [
            "/app/src/b.ts",
            "/app/src/a.ts?alt",
            "/app/src/a.ts",
            "/app/lib/z.ts",
        ] {
            assert!(p.record_module_rules(id, &rules));
        }
        let recorded = p.module_rules();
        let ids: Vec<&str> = recorded.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "/app/lib/z.ts",
                "/app/src/a.ts",
                "/app/src/a.ts?alt",
                "/app/src/b.ts"
            ]
        );
        assert!(recorded.iter().all(|(_, recorded)| *recorded == rules));
    }

    // Modules recorded, edited and dropped from several threads while the
    // sheet is read: it ends as the same recordings make it one at a time.
    #[test]
    fn recording_from_many_threads_ends_at_the_same_sheet() {
        const THREADS: usize = 4;
        const MODULES: usize = 12;
        let p = plugin(json!({}));
        let id = |thread: usize, module: usize| format!("/app/src/t{thread}/m{module}.ts");
        let rules = |thread: usize, module: usize, edit: usize| {
            let color = format!("rgb({thread}, {module}, {edit})");
            p.transform_source(Path::new(&id(thread, module)), &SRC.replace("red", &color))
                .unwrap()
                .unwrap()
                .rules
        };
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (p, id, rules) = (&p, &id, &rules);
                scope.spawn(move || {
                    for edit in 0..6 {
                        for module in 0..MODULES {
                            let id = id(thread, module);
                            p.record_module_rules(&id, &rules(thread, module, edit));
                            p.record_module_rules(&id, &rules(thread, module, edit));
                            p.clear_module_rules(&format!("/app/src/t{thread}/plain{module}.ts"));
                            // Every third module ends dropped.
                            if module % 3 == 0 {
                                p.clear_module_rules(&id);
                            }
                        }
                    }
                });
            }
            scope.spawn(|| {
                for _ in 0..40 {
                    p.stylesheet().unwrap();
                }
            });
        });

        let expected = plugin(json!({}));
        for thread in 0..THREADS {
            for module in (0..MODULES).filter(|module| module % 3 != 0) {
                expected.set_module_rules(&id(thread, module), rules(thread, module, 5));
            }
        }
        assert_eq!(p.stylesheet().unwrap(), expected.stylesheet().unwrap());
        assert_eq!(p.module_rules(), expected.module_rules());
    }

    // A panic while a sheet is assembled leaves the registry however far it
    // got. The store still holds every module, and the next sheet is made
    // from it.
    #[test]
    fn a_panic_while_assembling_costs_no_later_sheet() {
        let p = plugin(json!({}));
        let rules = |color: &str| {
            p.transform_source(Path::new("/app/src/a.ts"), &SRC.replace("red", color))
                .unwrap()
                .unwrap()
                .rules
        };
        let expected = plugin(json!({}));
        let record = |id: &str, color: &str| {
            assert!(p.record_module_rules(id, &rules(color)));
            expected.set_module_rules(id, rules(color));
        };
        record("/app/src/a.ts", "red");
        record("/app/src/b.ts", "blue");
        assert_eq!(p.stylesheet().unwrap(), expected.stylesheet().unwrap());
        record("/app/src/b.ts", "green");
        record("/app/src/c.ts", "blue");

        // Panics holding the assembly, without the hook's report.
        let panic_assembling = |spoil: &(dyn Fn(&mut Assembly) + Sync)| {
            std::thread::scope(|scope| {
                let assembling = scope.spawn(|| {
                    let mut assembly = p.assembly.lock().unwrap();
                    spoil(&mut assembly);
                    std::panic::resume_unwind(Box::new("assembling"));
                });
                assert!(assembling.join().is_err());
            });
            assert!(p.assembly.is_poisoned());
        };

        // As a sync that panics once it took the store's changes: nothing
        // is left to tell the registry of `b.ts` and `c.ts`. And a registry
        // that holds what the store does not, and lacks what it does.
        panic_assembling(&|assembly| {
            assembly.synced = p.generation();
            p.store.write().unwrap().unsynced.clear();
            assembly.registry.remove_file("/app/src/a.ts");
            assembly
                .registry
                .set_file_rules("/app/src/gone.ts", rules("black"));
        });
        let sheet = p.stylesheet().unwrap().unwrap();
        assert_eq!(Some(&sheet), expected.stylesheet().unwrap().as_ref());
        for color in ["red", "green", "blue"] {
            assert!(sheet.contains(&format!("{{color:{color}}}")), "{sheet}");
        }
        assert!(!sheet.contains("black"), "{sheet}");
        assert!(!p.assembly.is_poisoned());

        // The assembly goes on from there as any other.
        record("/app/src/a.ts", "pink");
        assert!(p.clear_module_rules("/app/src/c.ts"));
        expected.clear_module_rules("/app/src/c.ts");
        assert_eq!(p.stylesheet().unwrap(), expected.stylesheet().unwrap());
        assert_eq!(p.module_rules(), expected.module_rules());

        // With every module dropped since, there is no sheet.
        panic_assembling(&|_| {});
        for id in ["/app/src/a.ts", "/app/src/b.ts"] {
            assert!(p.clear_module_rules(id));
        }
        assert_eq!(p.stylesheet().unwrap(), None);
        assert!(!p.assembly.is_poisoned());
    }

    // StyleX 0.19.2 (#1817): the sheet joins `index.css` or `style.css` under
    // the hashed names bundlers give them, not only the bare ones.
    #[test]
    fn the_sheet_picks_index_then_style_then_the_first_stylesheet() {
        assert_eq!(pick_css_asset::<&str>(&[]), None);
        assert_eq!(pick_css_asset(&["assets/alpha-CcNWhK4e.css"]), Some(0));
        assert_eq!(
            pick_css_asset(&[
                "assets/alpha-CcNWhK4e.css",
                "assets/app-D9-TIKy6.css",
                "assets/index-34yaTJdr.css",
                "assets/index-CNE9Scto.css",
                "assets/style-LN7DM7FI.css",
            ]),
            Some(2),
            "the first index sheet"
        );
        assert_eq!(
            pick_css_asset(&[
                "assets/alpha-CcNWhK4e.css",
                "assets/style-LN7DM7FI.css",
                "assets/zed-D9-TIKy6.css",
            ]),
            Some(1),
            "a style sheet without an index one"
        );
        assert_eq!(
            pick_css_asset(&["assets/alpha-CcNWhK4e.css", "assets/app-D9-TIKy6.css"]),
            Some(0),
            "neither: the first sheet"
        );
        for (name, matches) in [
            ("index.css", true),
            ("assets/index.css", true),
            ("a/b/INDEX.CSS", true),
            ("assets/Index-AbCd_-12.css", true),
            ("assets/index-abcdefghijkl.css", true),
            // A hash under eight characters, or one with other characters.
            ("assets/index-abcdefg.css", false),
            ("assets/index-abcd.efgh.css", false),
            ("assets/index-abcdéfgh.css", false),
            ("assets/index-.css", false),
            ("assets/index2-abcdefgh.css", false),
            ("assets/reindex.css", false),
            ("assets/index.css.map", false),
            ("assets/index-abcdefgh/x.css", false),
            ("assets\\index.css", false),
            ("index", false),
            (".css", false),
            ("", false),
        ] {
            assert_eq!(is_css_asset_named(name, "index"), matches, "{name:?}");
        }
        assert!(is_css_asset_named("assets/style-BppDwkOu.css", "style"));
        assert!(!is_css_asset_named("assets/styles-BppDwkOu.css", "style"));
    }

    #[test]
    fn options_split_between_plugin_and_compiler() {
        // Plugin-only keys never reach the compiler (which rejects unknown keys).
        let p = plugin(json!({
            "devMode": "css-only",
            "useCSSLayers": true,
            "externalPackages": ["x"],
            "lightningcssOptions": {},
            "classNamePrefix": "q",
        }));
        assert_eq!(p.dev_mode(), DevMode::CssOnly);
        let out = p
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap();
        assert!(out.code.contains("\"q"), "{}", out.code);
        assert!(p.set_module_rules("/app/src/a.ts", out.rules));
        assert!(
            p.stylesheet()
                .unwrap()
                .unwrap()
                .contains("@layer priority1{")
        );
        // The plugin accepts any devMode string; an unknown one injects nothing.
        let other =
            StylexPlugin::new(&json!({ "devMode": "x" }), Path::new("/app"), false, false).unwrap();
        assert_eq!(other.dev_mode(), DevMode::Other);
        assert_eq!(other.virtual_module(RUNTIME_ID), None);
    }

    #[test]
    fn unknown_options_are_ignored_and_bad_values_defaulted() {
        let p = plugin(json!({
            "useRemForFontSize": true,
            "genConditionalClasses": true,
            "dev": "true",
            "classNamePrefix": "q",
        }));
        assert_eq!(p.warnings().len(), 1, "{:?}", p.warnings());
        assert!(
            p.warnings()[0].contains("options.dev"),
            "{:?}",
            p.warnings()
        );
        let out = p
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap();
        assert!(
            out.code.contains("\"q"),
            "the valid option still applies: {}",
            out.code
        );
        assert!(
            !out.code.contains("a__styles"),
            "dev defaulted to false: {}",
            out.code
        );
    }

    // StyleX 0.19.2 dropped `enableDebugClassNames`: a config that still sets
    // it compiles as if it did not.
    #[test]
    fn removed_debug_class_names_option_is_ignored() {
        let with = plugin(json!({ "debug": true, "enableDebugClassNames": true }));
        assert!(with.warnings().is_empty(), "{:?}", with.warnings());
        let without = plugin(json!({ "debug": true }));
        let compile = |p: &StylexPlugin| {
            p.transform_source(Path::new("/app/src/a.ts"), SRC)
                .unwrap()
                .unwrap()
        };
        let (a, b) = (compile(&with), compile(&without));
        assert_eq!(a.code, b.code);
        assert!(
            a.code.contains("\"x1e2nbdu\"") && !a.code.contains("color-x"),
            "class names stay hashed: {}",
            a.code
        );
    }

    // What a module's compile may import where its parse binds no value of
    // it: the runtime injection's module, and the import source an `sx`
    // prop reads.
    #[test]
    fn the_imports_a_compile_may_add() {
        const INJECT: &str = "@stylexjs/stylex/lib/stylex-inject";
        let may_add = |p: &StylexPlugin, source: &str, flagged: &[&str]| {
            let allocator = Allocator::default();
            let program = crate::api::parse_program(&allocator, source, "a.tsx").unwrap();
            p.may_add_import(&program, source, &|spec| flagged.contains(&spec))
        };
        let injecting = plugin(json!({ "runtimeInjection": true }));
        assert!(may_add(&injecting, SRC, &[INJECT]));
        assert!(!may_add(&injecting, SRC, &["@stylexjs/stylex"]));
        let named = plugin(json!({ "runtimeInjection": { "from": "my-inject", "as": "inject" } }));
        assert!(may_add(&named, SRC, &["my-inject"]));
        assert!(!may_add(&named, SRC, &[INJECT]));
        assert!(!may_add(
            &plugin(json!({})),
            SRC,
            &[INJECT, "@stylexjs/stylex"]
        ));

        // An `sx` prop reads the import sources the module names, or the
        // one its compile names when the module names none: the first the
        // config lists, which lists the built-in ones when it sets none.
        let p = plugin(json!({}));
        let typed = "import type { StyleXStyles } from 'stylex';\n\
                     export const A = ({ s }: { s: StyleXStyles }) => <div sx={s} />;\n";
        assert!(may_add(&p, typed, &["stylex"]));
        assert!(!may_add(&p, typed, &["@stylexjs/stylex", "react"]));
        let unnamed = "export const A = ({ s }: { s: unknown }) => <div sx={s} />;\n";
        let compiled = |p: &StylexPlugin| {
            p.transform_source(Path::new("/app/src/a.tsx"), unnamed)
                .unwrap()
                .unwrap()
                .code
        };
        assert!(compiled(&p).starts_with("import * as stylex from \"stylex\";"));
        assert!(may_add(&p, unnamed, &["stylex"]));
        assert!(!may_add(&p, unnamed, &["@stylexjs/stylex"]));
        let custom = plugin(json!({ "importSources": ["my-sx"] }));
        assert!(compiled(&custom).starts_with("import * as stylex from \"my-sx\";"));
        assert!(may_add(&custom, unnamed, &["my-sx"]));
        assert!(!may_add(&custom, unnamed, &["stylex", "@stylexjs/stylex"]));
        // Under another name, or none, `sx` is an attribute like any other.
        assert!(!may_add(
            &plugin(json!({ "sxPropName": false })),
            typed,
            &["stylex"]
        ));
        let renamed = plugin(json!({ "sxPropName": "css" }));
        assert!(!may_add(&renamed, typed, &["stylex"]));
        assert!(may_add(
            &renamed,
            &typed.replace("sx=", "css="),
            &["stylex"]
        ));
    }

    #[test]
    fn runtime_injection_collects_no_rules() {
        let p = plugin(json!({ "runtimeInjection": true }));
        let out = p
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap();
        assert!(!p.set_module_rules("/app/src/a.ts", out.rules));
        assert_eq!(p.stylesheet().unwrap(), None);
    }

    #[test]
    fn dev_follows_node_env_unless_set() {
        let dev = StylexPlugin::new(&json!({}), Path::new("/app"), true, false).unwrap();
        let out = dev
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap();
        assert!(out.code.contains("a__styles.root"), "{}", out.code);
        let prod =
            StylexPlugin::new(&json!({ "dev": false }), Path::new("/app"), true, false).unwrap();
        let out = prod
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap();
        assert!(!out.code.contains("a__styles.root"), "{}", out.code);
    }

    #[test]
    fn dependency_packages_are_the_apps_stylex_dependents() {
        let dir = std::env::temp_dir().join(format!("oj-stylex-deps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |rel: &str, body: &str| {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        write(
            "package.json",
            r#"{"dependencies":{"ui":"1","plain":"1","sealed":"1","peer-ui":"1","starred":"1","open":"1"},"devDependencies":{"custom":"1"}}"#,
        );
        write(
            "node_modules/ui/package.json",
            r#"{"dependencies":{"@stylexjs/stylex":"0.19.0"}}"#,
        );
        write(
            "node_modules/plain/package.json",
            r#"{"dependencies":{"react":"19"}}"#,
        );
        // An exports map hiding package.json: Node's resolve fails, so the
        // plugin never sees this one.
        write(
            "node_modules/sealed/package.json",
            r#"{"exports":{".":"./i.js"},"dependencies":{"@stylexjs/stylex":"0.19.0"}}"#,
        );
        write(
            "node_modules/peer-ui/package.json",
            r#"{"peerDependencies":{"@stylexjs/stylex":"*"}}"#,
        );
        // `./*` maps package.json to dist/package.json, which is not there:
        // Node's resolve fails. `./*` onto the root does expose it.
        write(
            "node_modules/starred/package.json",
            r#"{"exports":{".":"./i.js","./*":"./dist/*"},"dependencies":{"@stylexjs/stylex":"0.19.0"}}"#,
        );
        write(
            "node_modules/open/package.json",
            r#"{"exports":{".":"./i.js","./*":{"require":"./*"}},"dependencies":{"@stylexjs/stylex":"0.19.0"}}"#,
        );
        write(
            "node_modules/custom/package.json",
            r#"{"dependencies":{"my-sx":"1"}}"#,
        );
        let app = dir.join("src");
        std::fs::create_dir_all(&app).unwrap();

        assert_eq!(
            dependency_packages(&json!({}), &app),
            ["ui", "peer-ui", "open"]
        );
        assert_eq!(
            dependency_packages(
                &json!({ "importSources": [{ "from": "my-sx/sub", "as": "css" }], "externalPackages": ["extra"] }),
                &dir
            ),
            ["extra", "ui", "peer-ui", "open", "custom"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_tracks_modules_and_reports_changes() {
        let p = plugin(json!({}));
        assert_eq!(p.stylesheet().unwrap(), None);
        let rules = p
            .transform_source(Path::new("/app/src/a.ts"), SRC)
            .unwrap()
            .unwrap()
            .rules;
        assert!(p.set_module_rules("/app/src/a.ts", rules.clone()));
        assert!(
            !p.set_module_rules("/app/src/a.ts", rules),
            "same rules, no change"
        );
        assert_eq!(&*p.stylesheet().unwrap().unwrap(), ".x1e2nbdu{color:red}");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&calls);
        p.set_change_listener(std::sync::Arc::new(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert!(p.set_module_rules("/app/src/a.ts", Vec::new()));
        assert!(!p.set_module_rules("/app/src/a.ts", Vec::new()));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only a change notifies"
        );
        assert_eq!(p.stylesheet().unwrap(), None);
        // A module with no StyleX compiles to nothing.
        assert!(
            p.transform_source(Path::new("/app/src/b.ts"), "export const x = 1;\n")
                .unwrap()
                .is_none()
        );
    }
}
