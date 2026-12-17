// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack Start's `createServerFn` rewrites, one implementation for every
//! side so they agree on which calls are server functions and on their ids:
//! the server provider (the dev SSR module host and the server bundle) and the
//! client RPC stub (the client bundles).
//!
//! Which calls count is decided on the module's AST, as Start's compiler
//! decides it (`@tanstack/start-plugin-core`, start-compiler/compiler.js): a
//! module variable, exported or not, `const`, `let` or `var`, with or without
//! a type annotation, whose initializer is a method chain ending in
//! `.handler(..)` and rooted at the factory. The factory is `createServerFn`
//! as imported, under its own name or another (`import { createServerFn as
//! fn }`), or as a namespace import's member (`start.createServerFn()`), and
//! a chain may run through another module variable (`const factory =
//! createServerFn(); export const x = factory.handler(..)`), as the compiler's
//! `resolveExprKind` follows a binding to the call that made it a Builder.
//! The variable may come from another of the app's modules (`import { base }
//! from "./base"`, `export const base = createServerFn()` there), reached
//! through its re-exports, as the compiler's `resolveImportKind` follows the
//! import to the binding that made it a Builder; so may the factory itself
//! (`export { createServerFn } from "@tanstack/react-start"`). The import
//! may be that module's default export (`import base from "./base"`, `export
//! default createServerFn()` there), which the compiler's `findExportInModule`
//! reads as any other name, and its specifier an alias the app's resolver
//! knows (a tsconfig `paths` entry, a package.json `imports` entry), which
//! the compiler resolves with Vite's `this.resolve` (see [`FsModules`]). A
//! namespace import of the app's module names what that module exports
//! (`kit.createServerFn()`, `kit.base.handler(..)`), as the compiler's
//! `resolveCalleeKind` looks a namespace's member up. Each module a
//! resolution reaches is parsed once and a binding is resolved when a chain
//! names it, as the compiler reads a module into its `moduleCache` once and
//! memoizes a binding's `resolvedKind`, so the work grows with the modules
//! reached, not with the paths the imports reach them by. TypeScript's
//! `as`, `satisfies` and `!` around the chain are looked through
//! (`unwrapExpression`). A module that names the factory alone is read by
//! its top-level declarations (the compiler's fast scan,
//! `areAllKindsTopLevelOnly`), so a chain anywhere else is left as written;
//! one that also names another of the lookup kinds the environment compiles
//! (`LookupKindsPerEnv`, see [`walks_whole`]) is walked whole
//! (`babel.traverse`): a declarator at any depth is a server function, and
//! a rooted `.handler(..)` call that is not a variable's initializer (a
//! property of an object literal, a `return`, an `export default`) is the
//! compiler's `createServerFn must be assigned to a variable!`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, BindingPattern, CallExpression, Declaration, Expression, ImportDeclarationSpecifier,
    ModuleExportName, Program, Statement, VariableDeclaration, VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

pub use crate::env_fns::Env;

/// The factory's name as Start exports it.
const FACTORY: &str = "createServerFn";

/// Start's other factories, as its `detectKindsInCode` finds them in a
/// module's text (`KindDetectionPatterns`), with the environments whose
/// lookup kinds they are (`LookupKindsPerEnv`): `createMiddleware` is the
/// client's alone, the environment-only factories are both sides'. A module
/// naming none of its environment's is read by its top-level declarations
/// alone (`areAllKindsTopLevelOnly`); one naming any is walked whole.
const OTHER_FACTORIES: [(&str, &[Env]); 4] = [
    ("createMiddleware", &[Env::Client]),
    ("createIsomorphicFn", &[Env::Client, Env::Server]),
    ("createServerOnlyFn", &[Env::Client, Env::Server]),
    ("createClientOnlyFn", &[Env::Client, Env::Server]),
];

/// Whether the compiler walks a module whole for the environment, as its
/// `detectKindsInCode` decides it against `LookupKindsPerEnv`: the client
/// walks a module naming any of [`OTHER_FACTORIES`]; the server (the ssr
/// caller and the provider) one naming an environment-only factory, or one
/// with the `ClientOnlyJSX` kind's pattern (`<ClientOnly`, or an import
/// list naming `ClientOnly`), which the server alone compiles. A module
/// naming `createMiddleware` alone, then, is walked whole for the client
/// and read by its top-level declarations for the server.
pub fn walks_whole(code: &str, env: Env) -> bool {
    static CLIENT_ONLY_JSX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    OTHER_FACTORIES
        .iter()
        .any(|(name, envs)| envs.contains(&env) && code.contains(name))
        || (env == Env::Server
            && CLIENT_ONLY_JSX
                .get_or_init(|| {
                    regex::Regex::new(r"<ClientOnly|import\s*\{[^}]*\bClientOnly\b")
                        .expect("ClientOnlyJSX pattern")
                })
                .is_match(code))
}

/// The name `export default <expression>` is bound under in its module: no
/// identifier, so no variable of the module can take it.
const DEFAULT_EXPORT: &str = "export default";

/// The chain links the client drops (`stripMethodCall` in
/// handleCreateServerFn): the input validation runs on the server only.
const STRIPPED_LINKS: [&str; 2] = ["validator", "inputValidator"];

/// A `NAME = createServerFn(...)...handler(` module variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerFn {
    pub name: String,
    /// The handler sibling's name, `<name>_createServerFn_handler`, or
    /// `<name>_createServerFn_handler_<n>` when a declarator before it in
    /// the module took the name (the compiler's `functionNameSet` and
    /// `incrementFunctionNameVersion`). The function's id hashes this name.
    pub handler: String,
    /// Byte offset of the declaration statement (`export const`, `let`, ...).
    pub decl_start: usize,
    /// Byte offset just past the handler call's `(`.
    pub args_at: usize,
    /// Byte offset of the handler call's closing `)`.
    args_end: usize,
    /// The handler's first argument, as a span, when it has one.
    first_arg: Option<(usize, usize)>,
    /// `.validator(...)` / `.inputValidator(...)` links to delete on the
    /// client, as the span from the link's object end to the link's end.
    stripped_links: Vec<(usize, usize)>,
}

/// The id a server function is registered and called under in a build, as
/// Start's compiler gives it (`generateFunctionId` in build mode, with no
/// `serverFns.generateFunctionId` configured): the hex sha256 of
/// `"<app-relative path>--<name>_createServerFn_handler"` (the handler's
/// sibling name). An earlier Start encoded `"<path>#<name>"` as base64url,
/// which oj kept, so a client built by one tool could not call a server
/// built by the other.
pub fn server_fn_id(rel: &str, name: &str) -> String {
    handler_id(rel, &format!("{name}_createServerFn_handler"))
}

/// [`server_fn_id`] for a function whose handler sibling is `handler`
/// ([`ServerFn::handler`]): the hex sha256 of `"<path>--<handler>"`. The two
/// agree except for a name declared twice in one module, whose second
/// handler is `<name>_createServerFn_handler_1`.
pub fn handler_id(rel: &str, handler: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(format!("{rel}--{handler}").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whose ids a rewrite registers and calls the module's server functions
/// under: the two sides of a call must agree on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FnIds {
    /// [`handler_id`]: a build's, and the ids oj's own dev server resolves.
    Build,
    /// [`vite_dev_handler_id`]: the ids Start's own plugins give the same
    /// functions in Vite dev, for a module whose calls Start's dev resolver
    /// answers (a server environment the app's Vite runs).
    ViteDev,
}

impl FnIds {
    /// The id of the function whose handler sibling is `handler`.
    pub fn of(self, rel: &str, handler: &str) -> String {
        match self {
            FnIds::Build => handler_id(rel, handler),
            FnIds::ViteDev => vite_dev_handler_id(rel, handler),
        }
    }
}

/// The compiler's `incrementFunctionNameVersion`: a `_<n>` suffix counts up,
/// any other name takes `_1`.
fn increment_name_version(name: &str) -> String {
    let (base, count) = match name.rfind('_') {
        Some(at)
            if !name[at + 1..].is_empty() && name[at + 1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            (&name[..at], name[at + 1..].parse::<u64>().unwrap_or(0))
        }
        _ => (name, 0),
    };
    format!("{base}_{}", count + 1)
}

/// The id Start's own compiler gives the same function in Vite dev
/// (`generateFunctionId` in dev mode): `base64url(JSON.stringify({ file, export }))`,
/// `file` being the dev-server specifier of the split provider module
/// (`/<path>?tss-serverfn-split`) and `export` its handler. A module served
/// file by file, outside oj's bundles, is compiled by Start's plugin and calls
/// under this id.
pub fn vite_dev_server_fn_id(rel: &str, name: &str) -> String {
    vite_dev_handler_id(rel, &format!("{name}_createServerFn_handler"))
}

/// [`vite_dev_server_fn_id`] for a function whose handler sibling is
/// `handler` ([`ServerFn::handler`]): the `export` of the id is the
/// sibling's name, the `file` the provider module's dev specifier, which
/// Start's `createViteDevServerFnModuleSpecifierEncoder` writes
/// root-relative.
pub fn vite_dev_handler_id(rel: &str, handler: &str) -> String {
    use base64::Engine;
    let file = serde_json::Value::String(format!("/{rel}?tss-serverfn-split"));
    let export = serde_json::Value::String(handler.to_string());
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!("{{\"file\":{file},\"export\":{export}}}").as_bytes())
}

/// Whether `code` may declare a server function, as Start's compiler decides
/// which modules to read (`KindDetectionPatterns.ServerFn`): it names the
/// factory, or calls `.handler(..)`, whose chain may root at a builder another
/// module exports.
pub fn may_declare(code: &str) -> bool {
    static HANDLER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    code.contains(FACTORY)
        || HANDLER
            .get_or_init(|| regex::Regex::new(r"\.\s*handler\s*\(").expect("handler call regex"))
            .is_match(code)
}

/// The app's modules a chain may import its builder or factory from.
pub trait Modules {
    /// The module `specifier` names from the module at `from`, as its own
    /// app-relative path and its source. None for a specifier that is not one
    /// of the app's files (a package, a missing file): such a binding is
    /// nothing to the chain, as the compiler's unresolved import is.
    fn read(&self, from: &str, specifier: &str) -> Option<(String, String)>;
}

/// No other module: a chain roots in its own module only.
impl Modules for () {
    fn read(&self, _from: &str, _specifier: &str) -> Option<(String, String)> {
        None
    }
}

/// The app's files under `root`, a relative specifier resolved as Vite's
/// `tryCleanFsResolve` resolves it: the file as written; a `.js`, `.jsx`,
/// `.mjs` or `.cjs` import's TypeScript source; the default extensions in
/// Vite's order; then a directory's index. Any other specifier is resolved
/// by the app's resolver, as Start's compiler resolves an import with Vite's
/// `this.resolve` (start-compiler-plugin, the `resolveId` it hands
/// `StartCompiler`): a tsconfig `paths` alias (`@app/lib/base`) or a
/// package.json `imports` entry (`#lib/base`) names the app's module as a
/// relative specifier does, so a builder imported through one is followed on
/// both sides and the client calls the id the server registered. A file
/// outside the root or under `node_modules` is not the app's. Vite's
/// `resolve.alias` entries are not applied.
pub struct FsModules<'a> {
    root: &'a Path,
    /// Built when the first specifier that is not relative is asked for: a
    /// module whose chains root in itself or in a relative import needs none.
    resolver: std::sync::OnceLock<oj_resolver::OjResolver>,
    /// The app-relative paths read, in order, once each.
    reads: std::sync::Mutex<Vec<String>>,
    /// The relative imports asked for, app-relative as written (no
    /// extension added), once each, whether or not a file answered.
    asked: std::sync::Mutex<Vec<String>>,
    /// The other imports nothing answered, as `(importer, specifier)`.
    unresolved: std::sync::Mutex<Vec<(String, String)>>,
    /// How many files were read, a file read twice counted twice.
    loads: std::sync::atomic::AtomicUsize,
}

impl<'a> FsModules<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self {
            root,
            resolver: std::sync::OnceLock::new(),
            reads: std::sync::Mutex::new(Vec::new()),
            asked: std::sync::Mutex::new(Vec::new()),
            unresolved: std::sync::Mutex::new(Vec::new()),
            loads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The relative imports asked for, app-relative as written: which
    /// file answers one (none, or another once a file is created there)
    /// changes the answers given.
    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().map(|m| m.clone()).unwrap_or_default()
    }

    /// The imports that are not relative and that nothing answered, as
    /// `(importer, specifier)`: an alias to a file not there yet.
    pub fn unresolved(&self) -> Vec<(String, String)> {
        self.unresolved
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    }

    /// The app's module `specifier` (not relative) names from the module at
    /// `from`, app-relative, or None: what [`Self::unresolved`] lists, asked
    /// again.
    pub fn resolve(&self, from: &str, specifier: &str) -> Option<String> {
        self.resolve_aliased(from, specifier).flatten()
    }

    /// How many files were read, a file read twice counted twice.
    pub fn loads(&self) -> usize {
        self.loads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The app-relative paths of the modules read so far: what the answers
    /// given depend on, besides the modules they were given for.
    pub fn reads(&self) -> Vec<String> {
        self.reads.lock().map(|r| r.clone()).unwrap_or_default()
    }

    /// `specifier` (not relative) as the app's module it names: None when
    /// nothing answers it, `Some(None)` when what answers is not the app's.
    fn resolve_aliased(&self, from: &str, specifier: &str) -> Option<Option<String>> {
        // oxc's resolver, with the tsconfig that owns the importer applying
        // its `paths` as Vite 8's own resolver does (`resolve.tsconfigPaths`,
        // or vite-tsconfig-paths ahead of it). An app without either cannot
        // import through `paths` at all, so answering for it changes nothing.
        let resolver = self.resolver.get_or_init(|| {
            oj_resolver::OjResolver::with_settings(
                self.root,
                oj_resolver::ResolveSettings {
                    conditions: ["browser", "import", "module", "development", "default"]
                        .map(String::from)
                        .to_vec(),
                    tsconfig_paths: oj_resolver::TsconfigPaths::Native,
                    ..Default::default()
                },
            )
        });
        let resolved = resolver
            .resolve_from(&self.root.join(from), specifier)
            .ok()?;
        Some(self.app_module(&resolved))
    }

    /// `resolved` as the app's module, app-relative.
    fn app_module(&self, resolved: &Path) -> Option<String> {
        // The resolver answers with the real path; the root may be given
        // through a symlink.
        let rel = match resolved.strip_prefix(self.root) {
            Ok(rel) => slash(rel),
            Err(_) => slash(resolved.strip_prefix(self.root.canonicalize().ok()?).ok()?),
        };
        if rel.split('/').any(|part| part == "node_modules") {
            return None;
        }
        let ext = Path::new(&rel).extension().and_then(|e| e.to_str())?;
        EXTENSIONS.contains(&ext).then_some(rel)
    }
}

/// Vite's `DEFAULT_EXTENSIONS`, less `.json`, which declares nothing.
const EXTENSIONS: [&str; 6] = ["mjs", "js", "mts", "ts", "jsx", "tsx"];

impl Modules for FsModules<'_> {
    fn read(&self, from: &str, specifier: &str) -> Option<(String, String)> {
        let rel = if specifier.starts_with('.') {
            let dir = Path::new(from).parent().unwrap_or_else(|| Path::new(""));
            let base = normalize(&dir.join(specifier));
            push_once(&self.asked, slash(&base));
            resolve_file(self.root, &base)?
        } else {
            let Some(resolved) = self.resolve_aliased(from, specifier) else {
                push_once(&self.unresolved, (from.to_string(), specifier.to_string()));
                return None;
            };
            resolved?
        };
        let code = std::fs::read_to_string(self.root.join(&rel)).ok()?;
        self.loads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        push_once(&self.reads, rel.clone());
        Some((rel, code))
    }
}

fn push_once<T: PartialEq>(list: &std::sync::Mutex<Vec<T>>, item: T) {
    if let Ok(mut list) = list.lock() {
        if !list.contains(&item) {
            list.push(item);
        }
    }
}

/// The file a relative import written as `base` (app-relative, no extension
/// added) is answered by under `root`, app-relative, or None while no file
/// answers: what [`FsModules::asked`] lists, asked again.
pub fn resolve_relative(root: &Path, base: &str) -> Option<String> {
    resolve_file(root, Path::new(base))
}

/// `rel` (app-relative, normalized) as the file Vite would load, app-relative
/// with `/` separators, or None when no file answers.
fn resolve_file(root: &Path, rel: &Path) -> Option<String> {
    let file = |candidate: &Path| root.join(candidate).is_file().then(|| slash(candidate));
    if let Some(found) = file(rel) {
        return Some(found);
    }
    // `isPossibleTsOutput`: a JS import may name its TypeScript source.
    if let Some(ext) = rel.extension().and_then(|e| e.to_str()) {
        if matches!(ext, "js" | "jsx" | "mjs" | "cjs") {
            let mut candidates = vec![rel.with_extension(ext.replace("js", "ts"))];
            if ext == "js" {
                candidates.push(rel.with_extension("tsx"));
            }
            if let Some(found) = candidates.iter().find_map(|c| file(c)) {
                return Some(found);
            }
        }
    }
    let as_str = slash(rel);
    if let Some(found) = EXTENSIONS
        .iter()
        .find_map(|ext| file(Path::new(&format!("{as_str}.{ext}"))))
    {
        return Some(found);
    }
    if root.join(rel).is_dir() {
        return EXTENSIONS
            .iter()
            .find_map(|ext| file(&rel.join(format!("index.{ext}"))));
    }
    None
}

/// `path` without `.` and `..` segments.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    out
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Every server function declared in `code`, in source order. `path`, the
/// module's app-relative path, picks the parser's language and locates the
/// modules a chain imports from, read through `modules`. A module the parser
/// cannot read declares none, and so does one Start's compiler rejects (a
/// chain assigned to no variable, a destructured one, a spread handler
/// argument): the rewrites ([`rewrite_client`], [`rewrite_server_provider`],
/// [`rewrite_ssr_caller`]) fail on it with the compiler's message. The
/// module is read as the client's compiler reads it ([`walks_whole`] for
/// [`Env::Client`]); [`find_server_fns_for`] reads it for an environment.
pub fn find_server_fns(code: &str, path: &str, modules: &dyn Modules) -> Vec<ServerFn> {
    find_server_fns_for(code, path, modules, Env::Client)
}

/// [`find_server_fns`] as the compiler reads the module for `env`: whether
/// it is walked whole or by its top-level declarations is the
/// environment's ([`walks_whole`]), so a declarator inside a function is a
/// server function to the client of a module naming `createMiddleware`, and
/// nothing to its server.
pub fn find_server_fns_for(
    code: &str,
    path: &str,
    modules: &dyn Modules,
    env: Env,
) -> Vec<ServerFn> {
    if !may_declare(code) {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    if parsed.fatal_error {
        return Vec::new();
    }
    find_in(&parsed.program, code, path, modules, env).unwrap_or_default()
}

fn source_type(path: &str) -> SourceType {
    SourceType::from_path(path).unwrap_or_else(|_| SourceType::tsx())
}

/// The server functions of a parsed module, or the compiler's error for one
/// it rejects (`handleCreateServerFn`, thrown on every side).
fn find_in(
    program: &Program,
    code: &str,
    path: &str,
    modules: &dyn Modules,
    env: Env,
) -> Result<Vec<ServerFn>, ClientRewriteError> {
    let resolver = Resolver::new(modules);
    let module = resolver.load(path, program);
    let mut finder = ServerFnFinder {
        code,
        path,
        module: &module,
        resolver: &resolver,
        export_start: None,
        inits: HashSet::new(),
        inner: HashSet::new(),
        handlers: HashSet::new(),
        out: Vec::new(),
        error: None,
    };
    if walks_whole(code, env) {
        finder.visit_program(program);
    } else {
        // The compiler's fast scan: the module's top-level declarations.
        for (decl_start, var) in module_declarations(program) {
            for d in &var.declarations {
                finder.declare(decl_start, d);
            }
        }
    }
    match finder.error {
        Some(error) => Err(error),
        None => Ok(finder.out),
    }
}

/// The walk over a module for its server functions: every variable
/// declarator (the compiler's `getVariableDeclaratorForExpressionPath`
/// finds the declarator whose initializer a chain is, TypeScript's wrappers
/// aside), and every `.handler(..)` call that is no declarator's initializer
/// and no inner call of a longer chain (the compiler's `chainCallPaths`: a
/// call that is the object of a member expression a call is made on).
struct ServerFnFinder<'f, 'm> {
    code: &'f str,
    path: &'f str,
    module: &'f Module,
    resolver: &'f Resolver<'m>,
    /// The `export` statement's start, while its declaration is visited.
    export_start: Option<usize>,
    /// The calls that initialize a declarator, as spans.
    inits: HashSet<(u32, u32)>,
    /// The calls inside a longer chain, as spans.
    inner: HashSet<(u32, u32)>,
    /// The handler siblings named so far (the compiler's `functionNameSet`).
    handlers: HashSet<String>,
    out: Vec<ServerFn>,
    error: Option<ClientRewriteError>,
}

impl ServerFnFinder<'_, '_> {
    /// `call` as a chain ending in `.handler(..)` and rooted at the factory
    /// or a builder: how many of its links belong to the root, and the
    /// chain. Only such a chain declares a server function, so nothing is
    /// resolved for any other call: a `z.object(..)` or a `db.query()` reads
    /// no module.
    fn handler_chain<'c>(&self, call: &'c CallExpression<'c>) -> Option<(usize, Chain<'c>)> {
        let chain = chain_of(call);
        if chain.links.last().is_none_or(|last| last.name != "handler") {
            return None;
        }
        let names: Vec<&str> = chain.links.iter().map(|l| l.name).collect();
        let skip = self
            .module
            .rooted(self.resolver, &chain.root, chain.called, &names)?;
        Some((skip, chain))
    }

    fn fail(&mut self, message: String) {
        self.error.get_or_insert(ClientRewriteError(message));
    }

    /// The server function `d`, declared by the statement at `decl_start`,
    /// initializes, when it does.
    fn declare(&mut self, decl_start: usize, d: &VariableDeclarator<'_>) {
        let Some(init) = &d.init else {
            return;
        };
        let Expression::CallExpression(call) = init.get_inner_expression() else {
            return;
        };
        let Some((skip, chain)) = self.handler_chain(call) else {
            return;
        };
        let BindingPattern::BindingIdentifier(id) = &d.id else {
            return self.fail(format!(
                "oj: {}: createServerFn must be assigned to a simple identifier, not a destructuring pattern",
                self.path
            ));
        };
        let Some((last, before)) = chain.links[skip..].split_last() else {
            return;
        };
        let Some(args_at) = args_start(self.code, call, last.name_end) else {
            return;
        };
        // `createServerFn().validator() must be called with a validator!`,
        // thrown on every side before the handler is looked at.
        if let Some(empty) = before
            .iter()
            .find(|l| STRIPPED_LINKS.contains(&l.name) && !l.has_args)
        {
            return self.fail(format!(
                "oj: server function {} in {}: createServerFn().{}() must be called with a validator!",
                id.name, self.path, empty.name
            ));
        }
        let first_arg = match call.arguments.first() {
            // `handler() must be called with an expression, not a
            // SpreadElement`: a spread is no handler to replace or extract.
            Some(Argument::SpreadElement(_)) => {
                return self.fail(format!(
                    "oj: server function {} in {}: handler() must be called with an expression, not a SpreadElement",
                    id.name, self.path
                ));
            }
            Some(a) => {
                let span = a.span();
                Some((span.start as usize, span.end as usize))
            }
            None => None,
        };
        let mut handler = format!("{}_createServerFn_handler", id.name);
        while self.handlers.contains(&handler) {
            handler = increment_name_version(&handler);
        }
        self.handlers.insert(handler.clone());
        self.out.push(ServerFn {
            name: id.name.to_string(),
            handler,
            decl_start,
            args_at,
            args_end: call.span.end as usize - 1,
            first_arg,
            // The `.validator(..)` / `.inputValidator(..)` links the
            // client drops, as spans from each link's object end to its
            // end.
            stripped_links: before
                .iter()
                .filter(|l| STRIPPED_LINKS.contains(&l.name))
                .map(|l| (l.object_end, l.end))
                .collect(),
        });
    }
}

fn span_key(call: &CallExpression) -> (u32, u32) {
    (call.span.start, call.span.end)
}

impl<'a> Visit<'a> for ServerFnFinder<'_, '_> {
    fn visit_export_declaration(&mut self, it: &oxc_ast::ast::ExportDeclaration<'a>) {
        if matches!(it.declaration, Declaration::VariableDeclaration(_)) {
            self.export_start = Some(it.span.start as usize);
        }
        walk::walk_export_declaration(self, it);
        self.export_start = None;
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        let decl_start = self.export_start.take().unwrap_or(it.span.start as usize);
        for d in &it.declarations {
            if let Some(Expression::CallExpression(call)) =
                d.init.as_ref().map(Expression::get_inner_expression)
            {
                self.inits.insert(span_key(call));
            }
            self.declare(decl_start, d);
        }
        walk::walk_variable_declaration(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(m) = it.callee.without_parentheses() {
            if let Expression::CallExpression(object) = m.object.without_parentheses() {
                self.inner.insert(span_key(object));
            }
        }
        // A rooted chain that initializes no variable: the compiler's
        // `getVariableDeclaratorForExpressionPath` finds no declarator for
        // a property's value, a `return`, an `export default`, and
        // `handleCreateServerFn` throws.
        let key = span_key(it);
        if self.error.is_none()
            && !self.inits.contains(&key)
            && !self.inner.contains(&key)
            && self.handler_chain(it).is_some()
        {
            self.fail(format!(
                "oj: {}: createServerFn must be assigned to a variable!",
                self.path
            ));
        }
        walk::walk_call_expression(self, it);
    }
}

/// The module's variable declarations, exported or not, each with the
/// offset of its statement (the `export` when there is one).
fn module_declarations<'a>(
    program: &'a Program<'a>,
) -> impl Iterator<Item = (usize, &'a VariableDeclaration<'a>)> {
    program.body.iter().filter_map(|statement| match statement {
        Statement::VariableDeclaration(var) => Some((var.span.start as usize, &**var)),
        Statement::ExportDeclaration(export) => match &export.declaration {
            Declaration::VariableDeclaration(var) => Some((export.span.start as usize, &**var)),
            _ => None,
        },
        _ => None,
    })
}

/// The offset just past the `(` of `call`, whose callee's property ends at
/// `property_end`: after any type arguments, whitespace and comments.
fn args_start(code: &str, call: &CallExpression, property_end: usize) -> Option<usize> {
    let from = call
        .type_arguments
        .as_ref()
        .map_or(property_end, |t| t.span.end as usize);
    let at = skip_ws_and_comments(code.as_bytes(), from)?;
    (code.as_bytes()[at] == b'(').then_some(at + 1)
}

/// What a name stands for in a chain: Start's `Root` (the factory) and
/// `Builder` (a chain on it short of `.handler(..)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Factory,
    Builder,
    None,
}

/// As much of an expression as its kind depends on, owned, so a module's
/// variables can be kept after their AST is gone (the compiler keeps a
/// binding's initializer the same way, in `extractModuleInfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shape {
    /// A name: `base`, `createServerFn`.
    Name(String),
    /// A name's member: `start.createServerFn`, `fns.base`.
    Member(String, String),
    /// Calls on a root: the root itself when `called` (`createServerFn(..)`,
    /// `factory(..)`), then the method calls in `links`, in source order
    /// (`createServerFn().validator(..).handler(..)` is the called
    /// `createServerFn` with the links `validator`, `handler`).
    Chain {
        root: Box<Shape>,
        called: bool,
        links: Vec<String>,
    },
    /// Anything else: an object literal, a `new`, an arrow function.
    Other,
}

/// `expr` as a shape, looked at without its parentheses.
fn shape(expr: &Expression) -> Shape {
    match expr.without_parentheses() {
        Expression::Identifier(id) => Shape::Name(id.name.to_string()),
        Expression::StaticMemberExpression(m) => match m.object.without_parentheses() {
            Expression::Identifier(object) => {
                Shape::Member(object.name.to_string(), m.property.name.to_string())
            }
            _ => Shape::Other,
        },
        Expression::CallExpression(call) => {
            let chain = chain_of(call);
            Shape::Chain {
                root: Box::new(chain.root),
                called: chain.called,
                links: chain.links.iter().map(|l| l.name.to_string()).collect(),
            }
        }
        _ => Shape::Other,
    }
}

/// A method call of a chain: its name, where the name ends, where its
/// object ends and where the call ends.
struct Link<'a> {
    name: &'a str,
    name_end: usize,
    object_end: usize,
    end: usize,
    /// Whether the call has an argument.
    has_args: bool,
}

/// A call as the chain it ends: the innermost expression the calls are
/// made on, whether that root is itself called, and the method calls in
/// source order, `call` the last of them.
struct Chain<'a> {
    root: Shape,
    called: bool,
    links: Vec<Link<'a>>,
}

fn chain_of<'a>(call: &'a CallExpression<'a>) -> Chain<'a> {
    let mut links = Vec::new();
    let mut call = call;
    loop {
        let callee = call.callee.without_parentheses();
        let Expression::StaticMemberExpression(m) = callee else {
            links.reverse();
            return Chain {
                root: shape(callee),
                called: true,
                links,
            };
        };
        links.push(Link {
            name: m.property.name.as_str(),
            name_end: m.property.span.end as usize,
            object_end: m.object.span().end as usize,
            end: call.span.end as usize,
            has_args: !call.arguments.is_empty(),
        });
        match m.object.without_parentheses() {
            Expression::CallExpression(inner) => call = inner,
            object => {
                links.reverse();
                return Chain {
                    root: shape(object),
                    called: false,
                    links,
                };
            }
        }
    }
}

/// A module as the resolution reads it, Start's `ModuleInfo`
/// (`extractModuleInfo`): its imports, its variables' initializers as shapes
/// and its exports, owned, so a module that several imports reach is parsed
/// once and kept. What a name stands for is resolved when a chain asks for
/// it and memoized, as the compiler resolves a binding
/// (`resolveIdentifierKind`, `binding.resolvedKind`).
#[derive(Default)]
struct Module {
    /// The module's own app-relative path, which its imports resolve from.
    path: String,
    /// Named and default imports: the local name to the specifier and the
    /// imported name (`default` for a default import).
    imports: HashMap<String, (String, String)>,
    /// Namespace imports, the local name to the specifier. A package's
    /// `createServerFn` member is the factory; a member of the app's own
    /// module is what that module exports under the name.
    namespaces: HashMap<String, String>,
    /// Module variables, exported or not, by name.
    variables: HashMap<String, Shape>,
    /// What the module exports under a name, as the local name it is.
    exports: HashMap<String, String>,
    /// `export { local as name } from "./x"`: the exported name to the
    /// specifier and the name it has there.
    re_exports: HashMap<String, (String, String)>,
    /// `export * from "./x"` specifiers, in order.
    export_all: Vec<String>,
    /// The kinds resolved so far, `None` while a name is being resolved so
    /// a cycle through it ends there (the compiler's `visited`).
    kinds: RefCell<HashMap<String, Kind>>,
}

impl Module {
    fn of(program: &Program, path: &str) -> Self {
        let mut module = Module {
            path: path.to_string(),
            ..Module::default()
        };
        for statement in &program.body {
            match statement {
                Statement::ImportDeclaration(import) => {
                    let source = crate::lit_str(import.source.value);
                    for specifier in import.specifiers.iter().flatten() {
                        match specifier {
                            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                                module.imports.insert(
                                    s.local.name.to_string(),
                                    (source.to_string(), export_name(&s.imported).to_string()),
                                );
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                                module.imports.insert(
                                    s.local.name.to_string(),
                                    (source.to_string(), "default".to_string()),
                                );
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                                module
                                    .namespaces
                                    .insert(s.local.name.to_string(), source.to_string());
                            }
                        }
                    }
                }
                Statement::VariableDeclaration(var) => module.declare(var, false),
                Statement::ExportDeclaration(export) => {
                    if let Declaration::VariableDeclaration(var) = &export.declaration {
                        module.declare(var, true);
                    }
                }
                Statement::ExportNamedDeclaration(export) => {
                    for s in &export.specifiers {
                        module.exports.insert(
                            export_name(&s.exported).to_string(),
                            export_name(&s.local).to_string(),
                        );
                    }
                }
                Statement::ExportFromDeclaration(export) => {
                    let source = crate::lit_str(export.source.value);
                    for s in &export.specifiers {
                        module.re_exports.insert(
                            export_name(&s.exported).to_string(),
                            (source.to_string(), export_name(&s.local).to_string()),
                        );
                    }
                }
                Statement::ExportAllDeclaration(export) if export.exported.is_none() => {
                    module
                        .export_all
                        .push(crate::lit_str(export.source.value).to_string());
                }
                // `export default base` is the binding `base`; `export
                // default createServerFn()` is bound under a name of its own,
                // as the compiler's `extractModuleInfoFromAst` binds it. A
                // function or a class is neither factory nor builder, and is
                // the module's default all the same: an `export *` is not
                // asked for it.
                Statement::ExportDefaultDeclaration(export) => {
                    let local = match export.declaration.as_expression() {
                        Some(expr) => match shape(expr.get_inner_expression()) {
                            Shape::Name(name) => name,
                            other => {
                                module.variables.insert(DEFAULT_EXPORT.to_string(), other);
                                DEFAULT_EXPORT.to_string()
                            }
                        },
                        None => DEFAULT_EXPORT.to_string(),
                    };
                    module.exports.insert("default".to_string(), local);
                }
                _ => {}
            }
        }
        module
    }

    /// The variables `var` declares with an initializer, exported when
    /// `exported`.
    fn declare(&mut self, var: &VariableDeclaration, exported: bool) {
        for d in &var.declarations {
            let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) else {
                continue;
            };
            self.variables
                .insert(id.name.to_string(), shape(init.get_inner_expression()));
            if exported {
                self.exports
                    .insert(id.name.to_string(), id.name.to_string());
            }
        }
    }

    /// What a local name stands for: an import (the factory from a
    /// package, or what the app's module exports under the imported name),
    /// or a variable's initializer. Resolved once. The name alone decides
    /// nothing, as the compiler's `resolveIdentifierKind` reads the binding
    /// and not the name: a module's own `function createServerFn()` is no
    /// factory, and a call on it is left as written.
    fn kind_of_name(&self, resolver: &Resolver, name: &str) -> Kind {
        if let Some(kind) = self.kinds.borrow().get(name) {
            return *kind;
        }
        self.kinds.borrow_mut().insert(name.to_string(), Kind::None);
        let kind = if let Some((source, imported)) = self.imports.get(name) {
            resolver.exported_kind(&self.path, source, imported)
        } else if let Some(init) = self.variables.get(name) {
            self.kind_of_shape(resolver, init)
        } else {
            Kind::None
        };
        self.kinds.borrow_mut().insert(name.to_string(), kind);
        kind
    }

    /// What a variable's initializer makes it: the factory under another
    /// name, a builder, or neither.
    fn kind_of_shape(&self, resolver: &Resolver, init: &Shape) -> Kind {
        match init {
            Shape::Name(name) => self.kind_of_name(resolver, name),
            Shape::Member(..) => {
                if self.is_factory(resolver, init) {
                    Kind::Factory
                } else {
                    Kind::None
                }
            }
            Shape::Chain {
                root,
                called,
                links,
            } => {
                let names: Vec<&str> = links.iter().map(String::as_str).collect();
                match self.rooted(resolver, root, *called, &names) {
                    Some(skip) if names[skip..].last() != Some(&"handler") => Kind::Builder,
                    _ => Kind::None,
                }
            }
            Shape::Other => Kind::None,
        }
    }

    /// What `object.property` stands for when `object` is a namespace
    /// import: what the module it names exports as `property`, a package's
    /// `createServerFn` being the factory (the compiler's `resolveCalleeKind`
    /// resolves a namespace's member as an import of that name).
    fn member_kind(&self, resolver: &Resolver, object: &str, property: &str) -> Kind {
        match self.namespaces.get(object) {
            Some(specifier) => resolver.exported_kind(&self.path, specifier, property),
            None => Kind::None,
        }
    }

    /// Whether `shape` is the factory: a name bound to it, or a namespace
    /// import's member that is it.
    fn is_factory(&self, resolver: &Resolver, shape: &Shape) -> bool {
        match shape {
            Shape::Name(name) => self.kind_of_name(resolver, name) == Kind::Factory,
            Shape::Member(object, property) => {
                self.member_kind(resolver, object, property) == Kind::Factory
            }
            _ => false,
        }
    }

    /// Whether `shape` names a builder: a local bound to one, or a member of
    /// a namespace import of the app's module that exports one.
    fn is_builder(&self, resolver: &Resolver, shape: &Shape) -> bool {
        match shape {
            Shape::Name(name) => self.kind_of_name(resolver, name) == Kind::Builder,
            Shape::Member(object, property) => {
                self.member_kind(resolver, object, property) == Kind::Builder
            }
            _ => false,
        }
    }

    /// Whether a chain of `links` on `root` (called itself when `called`)
    /// is rooted at the factory or at a builder: how many of the links
    /// belong to the root (`start.createServerFn()` reads as the name
    /// `start` with a first link `createServerFn`, which is the factory's
    /// call, not a link of the chain), or None when it is not rooted. A
    /// called builder is a builder (the compiler's `resolveExprKind`: a call
    /// whose callee is the root or a builder is a builder), so a factory
    /// held in a variable (`const withAuth = createServerFn().middleware([m])`)
    /// roots `withAuth().handler(..)` and `withAuth().middleware([..])`.
    fn rooted(
        &self,
        resolver: &Resolver,
        root: &Shape,
        called: bool,
        links: &[&str],
    ) -> Option<usize> {
        if called {
            return (self.is_factory(resolver, root) || self.is_builder(resolver, root))
                .then_some(0);
        }
        if self.is_builder(resolver, root) {
            return Some(0);
        }
        match (root, links.first()) {
            (Shape::Name(object), Some(first))
                if self.member_kind(resolver, object, first) == Kind::Factory =>
            {
                Some(1)
            }
            _ => None,
        }
    }

    /// The module that exports `name` for this one: itself, through `export
    /// const`, `export { local as name }` or `export { .. } from`, or the
    /// first of its `export * from` modules that does, in order. It is the
    /// compiler's `findExportInModule`: a module is looked at once in a
    /// search (`visited`, its `visitedModules`), each search starting anew,
    /// and the first binding found is the answer whatever it is bound to.
    fn exporter(
        self: &Rc<Self>,
        resolver: &Resolver,
        name: &str,
        visited: &mut std::collections::HashSet<String>,
    ) -> Option<Rc<Module>> {
        if !visited.insert(self.path.clone()) {
            return None;
        }
        if self.exports.contains_key(name) || self.re_exports.contains_key(name) {
            return Some(self.clone());
        }
        self.export_all.iter().find_map(|specifier| {
            resolver
                .resolve(&self.path, specifier)?
                .exporter(resolver, name, visited)
        })
    }

    /// What the module's own export `name` stands for.
    fn own_export_kind(&self, resolver: &Resolver, name: &str) -> Kind {
        if let Some(local) = self.exports.get(name) {
            return self.kind_of_name(resolver, local);
        }
        match self.re_exports.get(name) {
            Some((specifier, local)) => resolver.exported_kind(&self.path, specifier, local),
            None => Kind::None,
        }
    }
}

/// A specifier as a module names it: the module's path and the specifier.
type ImportKey = (String, String);

/// The modules one resolution has read, shared by every module it reaches,
/// as the compiler's `moduleCache` is shared by a compile: each module is
/// parsed once, and what it exports under a name is resolved once. Without
/// this, following an import meant parsing the module it names and, from
/// there, every module that one imports, over again for each name asked
/// and each path the imports reached it by: the modules of a `lib/`
/// directory that use one another, or a chain of modules each binding two
/// names to the next's, took a time exponential in their number, and the
/// scan for the server-function resolver at startup never ended.
struct Resolver<'m> {
    modules: &'m dyn Modules,
    /// The modules read, by app-relative path.
    loaded: RefCell<HashMap<String, Rc<Module>>>,
    /// What a specifier named from a module: None for one that is not the
    /// app's (a package, a missing file) or that the parser cannot read.
    resolved: RefCell<HashMap<ImportKey, Option<Rc<Module>>>>,
    /// What a module exports under a name, by path and name; `None` while
    /// it is being resolved, so a cycle of bindings ends there. A binding
    /// leads to one other at most (an import to the export it names, a
    /// variable to its initializer's root), so a name on a cycle, or
    /// leading to one, is bound to nothing: the None is its answer.
    exported: RefCell<HashMap<(String, String), Kind>>,
}

impl<'m> Resolver<'m> {
    fn new(modules: &'m dyn Modules) -> Self {
        Resolver {
            modules,
            loaded: RefCell::new(HashMap::new()),
            resolved: RefCell::new(HashMap::new()),
            exported: RefCell::new(HashMap::new()),
        }
    }

    /// `program`, the module at `path`, read and kept.
    fn load(&self, path: &str, program: &Program) -> Rc<Module> {
        let module = Rc::new(Module::of(program, path));
        self.loaded
            .borrow_mut()
            .insert(path.to_string(), module.clone());
        module
    }

    /// The module `specifier` names from the module at `from`.
    fn resolve(&self, from: &str, specifier: &str) -> Option<Rc<Module>> {
        let key = (from.to_string(), specifier.to_string());
        if let Some(found) = self.resolved.borrow().get(&key) {
            return found.clone();
        }
        let module = self.modules.read(from, specifier).and_then(|(path, code)| {
            let loaded = self.loaded.borrow().get(&path).cloned();
            if let Some(module) = loaded {
                return Some(module);
            }
            let allocator = Allocator::default();
            let parsed = Parser::new(&allocator, &code, source_type(&path)).parse();
            (!parsed.fatal_error).then(|| self.load(&path, &parsed.program))
        });
        self.resolved.borrow_mut().insert(key, module.clone());
        module
    }

    /// What the module `specifier` names from the module at `from` exports
    /// as `name`. None for a module that is not the app's, that the parser
    /// cannot read, or that exports no such name; but a package's
    /// `createServerFn`, re-exported by the app's module, is the factory, as
    /// a direct import of it is.
    fn exported_kind(&self, from: &str, specifier: &str, name: &str) -> Kind {
        // The compiler's `knownRootImports` fast path: the factory imported
        // from a TanStack package is it, and no module is read for it.
        if specifier.starts_with("@tanstack/") && name == FACTORY {
            return Kind::Factory;
        }
        // A module that is not the app's (a package, a missing file) exports
        // nothing the compiler knows: its `resolveKnownImportKind` answers
        // for TanStack's packages alone, and `getModuleInfo` fails on a
        // package it cannot load. A `createServerFn` from `some-lib` is no
        // factory.
        let Some(module) = self.resolve(from, specifier) else {
            return Kind::None;
        };
        let key = (module.path.clone(), name.to_string());
        if let Some(kind) = self.exported.borrow().get(&key) {
            return *kind;
        }
        self.exported.borrow_mut().insert(key.clone(), Kind::None);
        let kind = module
            .exporter(self, name, &mut std::collections::HashSet::new())
            .map_or(Kind::None, |exporter| exporter.own_export_kind(self, name));
        self.exported.borrow_mut().insert(key, kind);
        kind
    }
}

fn export_name<'a>(name: &'a ModuleExportName) -> &'a str {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.as_str(),
        ModuleExportName::IdentifierReference(id) => id.name.as_str(),
        ModuleExportName::StringLiteral(lit) => crate::lit_str(lit.value),
    }
}

/// The server provider: every server function grows a sibling
/// `NAME_createServerFn_handler = createServerRpc(meta, ...)` export, passed as
/// the handler's first argument. Adds no lines, so stack traces keep their
/// positions. `rel` is the app-relative path, `modules` reads the app's
/// other modules for an imported builder. `None` when the module declares no
/// server function.
pub fn rewrite_server(code: &str, rel: &str, modules: &dyn Modules) -> Option<String> {
    if !may_declare(code) {
        return None;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(rel)).parse();
    if parsed.fatal_error {
        return None;
    }
    let fns = find_in(&parsed.program, code, rel, modules, Env::Server).unwrap_or_default();
    if fns.is_empty() {
        return None;
    }
    // After the directive prologue (or a hashbang), as the compiler
    // unshifts its import into the body; first among the edits at its
    // offset (the sort is stable).
    let at = prologue_end(&parsed.program, code);
    let mut edits: Vec<(usize, String)> = vec![(
        at,
        format!(
            "{}import {{ createServerRpc }} from \"@tanstack/react-start/server-rpc\"; ",
            prologue_sep(&parsed.program, code, at)
        ),
    )];
    for ServerFn {
        name,
        handler,
        decl_start,
        args_at,
        ..
    } in fns
    {
        let id = handler_id(rel, &handler);
        let meta = format!("{{ id: {id:?}, name: {name:?}, filename: {rel:?} }}");
        edits.push((
            decl_start,
            format!(
                "export const {handler} = createServerRpc({meta}, (opts) => {name}.__executeServer(opts)); "
            ),
        ));
        edits.push((args_at, format!("{handler}, ")));
    }
    edits.sort_by_key(|(at, _)| *at);
    let mut out = String::with_capacity(code.len() + 256);
    let mut last = 0;
    for (at, text) in edits {
        out.push_str(&code[last..at]);
        out.push_str(&text);
        last = at;
    }
    out.push_str(&code[last..]);
    Some(out)
}

/// A client rewrite that could not be applied: a server function whose
/// handler call has no argument to replace would ship its handler to the
/// browser, so this is fatal.
/// The compiler's `providerHmrAcceptTemplate`, as Babel prints it.
const PROVIDER_HOT_ACCEPT: &str = "if (import.meta.hot) {\n  import.meta.hot.accept(() => {});\n}\nif (import.meta.webpackHot) {\n  import.meta.webpackHot.accept(() => {});\n}\n";

/// Start's provider module (`<file>?tss-serverfn-split`, what the resolver
/// imports): [`rewrite_server`]'s handler siblings, with the module's own
/// exports made local as the compiler's safeRemoveExports makes them (an
/// `export const`, `export function` or `export class` loses its `export`,
/// an `export { a, b }` list goes, an `export default` of a named function
/// or class keeps the declaration; `export enum`, `export namespace`,
/// `export *` and `export * as ns` stay) and the siblings as the module's
/// only exports. Each handler call's arguments become the sibling and the
/// handler alone, as the compiler sets them (`[extractedFnIdentifier,
/// serverFnNode]`). Lines stay where they were.
pub fn rewrite_server_provider(
    code: &str,
    rel: &str,
    modules: &dyn Modules,
) -> Result<Option<String>, ClientRewriteError> {
    rewrite_server_provider_with(code, rel, modules, FnIds::Build, false)
}

/// [`rewrite_server_provider`] under `ids`, and for `dev` with the hot
/// accept the compiler appends in dev mode (`providerHmrAcceptTemplate`):
/// a provider module accepts its own update, so an edit to a server
/// function's module reloads nothing above it.
pub fn rewrite_server_provider_with(
    code: &str,
    rel: &str,
    modules: &dyn Modules,
    ids: FnIds,
    dev: bool,
) -> Result<Option<String>, ClientRewriteError> {
    use oxc_ast::ast::{Declaration, ExportDefaultDeclarationKind};
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(rel)).parse();
    if parsed.fatal_error {
        return Ok(None);
    }
    let fns = find_in(&parsed.program, code, rel, modules, Env::Server)?;
    if fns.is_empty() {
        return Ok(None);
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut handlers: Vec<String> = Vec::new();
    for ServerFn {
        name,
        handler,
        decl_start,
        args_at,
        args_end,
        first_arg,
        ..
    } in &fns
    {
        let id = ids.of(rel, handler);
        let meta = format!("{{ id: {id:?}, name: {name:?}, filename: {rel:?} }}");
        let handler = handler.clone();
        edits.push((
            *decl_start,
            *decl_start,
            format!(
                "const {handler} = createServerRpc({meta}, (opts) => {name}.__executeServer(opts)); "
            ),
        ));
        // The handler is a deep clone in the compiler's output (new nodes),
        // so nothing declared inside it is a dead-code candidate any more:
        // the whole argument list is replaced, carrying nothing over. A
        // `.handler()` with nothing to clone fails on this side as on the
        // callers' (the compiler's `createServerFn must be called with a
        // "handler" property!`, thrown whatever the environment).
        let Some((start, end)) = first_arg else {
            return Err(ClientRewriteError(format!(
                "oj: server function {name} in {rel}: createServerFn must be called with a \"handler\" property!"
            )));
        };
        let args = format!("{handler}, {}", &code[*start..*end]);
        edits.push((*args_at, *args_end, args));
        handlers.push(handler);
    }
    let mut whole: Vec<(u32, u32)> = Vec::new();
    for stmt in &parsed.program.body {
        match stmt {
            Statement::ExportDeclaration(d)
                if matches!(
                    d.declaration,
                    Declaration::VariableDeclaration(_)
                        | Declaration::FunctionDeclaration(_)
                        | Declaration::ClassDeclaration(_)
                ) =>
            {
                edits.push((
                    d.span.start as usize,
                    d.declaration.span().start as usize,
                    String::new(),
                ))
            }
            // Whole statements, removed under the dead-code pass's ASI rule:
            // nothing left where the neighbours stay apart, `;` where an
            // expression before would run into a `[` or `(` after.
            Statement::ExportNamedDeclaration(d) => whole.push((d.span.start, d.span.end)),
            Statement::ExportFromDeclaration(d) => whole.push((d.span.start, d.span.end)),
            Statement::ExportDefaultDeclaration(d) => {
                let named = match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) if f.id.is_some() => {
                        Some(f.span.start)
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(c) if c.id.is_some() => {
                        Some(c.span.start)
                    }
                    _ => None,
                };
                if let Some(start) = named {
                    edits.push((d.span.start as usize, start as usize, String::new()));
                }
            }
            _ => {}
        }
    }
    if !whole.is_empty() {
        let edges = crate::dce::stmt_edges(code, &parsed.program.body);
        let leading = crate::dce::directives_end_safe(code, &parsed.program.directives);
        let removed: HashSet<u32> = whole.iter().map(|(start, _)| *start).collect();
        for (start, end) in whole {
            let text = edges
                .iter()
                .position(|e| e.start == start)
                .map_or(";", |at| {
                    crate::dce::removed_statement_text(&edges, at, &removed, leading)
                });
            edits.push((start as usize, end as usize, text.to_string()));
        }
    }
    edits.push((
        code.len(),
        code.len(),
        format!(
            "\nexport {{ {} }};\n{}",
            handlers.join(", "),
            if dev { PROVIDER_HOT_ACCEPT } else { "" }
        ),
    ));
    // Front to back; at one position, an insertion before a deletion, so the
    // sibling lands before the declaration the `export` left.
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = String::with_capacity(code.len() + 256);
    let mut step = Vec::with_capacity(edits.len());
    let mut last = 0;
    for (start, end, text) in edits {
        out.push_str(&code[last..start]);
        let lines = code[start..end]
            .matches('\n')
            .count()
            .saturating_sub(text.matches('\n').count());
        out.push_str(&text);
        out.push_str(&"\n".repeat(lines));
        step.push(crate::dce::Replaced {
            start,
            end,
            len: text.len() + lines,
            moved: Vec::new(),
        });
        last = end;
    }
    out.push_str(&code[last..]);
    let mut map = crate::dce::EditMap::default();
    map.push(step);
    // The compiler then runs its dead-code pass with the candidates it found
    // before the edit (`findReferencedIdentifiers`): with the exports local,
    // an exported declaration nothing reads goes (the route and its
    // component, the imports only they used), as its export had it read;
    // what nothing read before (`const unused = sideEffect();`), or was
    // removable already (a self-recursive helper), is no candidate and
    // stays. The siblings stay, exported.
    let out = crate::dce::drop_dead_bindings(code, out, rel, &map);
    let at = prologue_end(&parsed.program, code);
    let sep = prologue_sep(&parsed.program, code, at);
    Ok(Some(format!(
        "{}{sep}import {{ createServerRpc }} from \"@tanstack/react-start/server-rpc\"; {}",
        &out[..at],
        &out[at..]
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientRewriteError(pub String);

impl std::fmt::Display for ClientRewriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ClientRewriteError {}

/// The client caller, edited on the module's AST the way TanStack's
/// `handleCreateServerFn` edits its Babel AST: the handler's first argument
/// becomes `createClientRpc(id)` and every `.validator()` / `.inputValidator()`
/// link is dropped, so neither the handler nor the validator reaches the
/// browser. A module-level binding only the dropped code used goes too, as
/// Start's dead-code pass drops it. Line counts are kept. `rel` is the
/// app-relative path, which also picks the parser's language; `modules` reads
/// the app's other modules for an imported builder. `Ok(None)` when the module
/// declares no server function. A module that names the factory but does not
/// parse is an error: it may hold a handler that would ship.
pub fn rewrite_client(
    code: &str,
    rel: &str,
    modules: &dyn Modules,
) -> Result<Option<String>, ClientRewriteError> {
    rewrite_callers(code, rel, modules, Caller::Client, FnIds::Build)
}

/// Start's build-time server module that is not the provider (its compiler's
/// "ssr" caller): each handler becomes `createSsrRpc("<id>")`, a stub that
/// reaches the handler through the resolver's `getServerFnById`, and the
/// module imports it from `@tanstack/react-start/ssr-rpc`. The handler's
/// body lives in the provider module alone ([`rewrite_server_provider`]), a
/// chunk of its own that loads when first called; oj kept every handler in
/// the module that declared it, so a server function's module was one
/// chunk where `vite build` writes two. Validators stay (the compiler strips
/// them for the client only).
pub fn rewrite_ssr_caller(
    code: &str,
    rel: &str,
    modules: &dyn Modules,
) -> Result<Option<String>, ClientRewriteError> {
    rewrite_ssr_caller_with(code, rel, modules, FnIds::Build)
}

/// [`rewrite_ssr_caller`] under `ids`.
pub fn rewrite_ssr_caller_with(
    code: &str,
    rel: &str,
    modules: &dyn Modules,
    ids: FnIds,
) -> Result<Option<String>, ClientRewriteError> {
    rewrite_callers(code, rel, modules, Caller::Ssr, ids)
}

#[derive(Clone, Copy)]
enum Caller {
    Client,
    Ssr,
}

impl Caller {
    /// The environment whose compiler reads the module ([`walks_whole`]).
    fn env(self) -> Env {
        match self {
            Caller::Client => Env::Client,
            Caller::Ssr => Env::Server,
        }
    }

    fn stub(self) -> &'static str {
        match self {
            Caller::Client => "createClientRpc",
            Caller::Ssr => "createSsrRpc",
        }
    }

    fn import(self) -> &'static str {
        match self {
            Caller::Client => "@tanstack/react-start/client-rpc",
            Caller::Ssr => "@tanstack/react-start/ssr-rpc",
        }
    }

    /// The side a parse failure's message names.
    fn side(self) -> &'static str {
        match self {
            Caller::Client => "the client",
            Caller::Ssr => "the server's callers",
        }
    }
}

fn rewrite_callers(
    code: &str,
    rel: &str,
    modules: &dyn Modules,
    caller: Caller,
    ids: FnIds,
) -> Result<Option<String>, ClientRewriteError> {
    if !may_declare(code) {
        return Ok(None);
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(rel)).parse();
    if parsed.fatal_error {
        if !code.contains(FACTORY) {
            return Ok(None);
        }
        return Err(ClientRewriteError(format!(
            "oj: could not parse {rel} to rewrite its server functions for {}",
            caller.side()
        )));
    }
    let fns = find_in(&parsed.program, code, rel, modules, caller.env())?;
    if fns.is_empty() {
        return Ok(None);
    }

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for f in &fns {
        // Start's message on every side (the provider's too).
        let Some((arg_start, arg_end)) = f.first_arg else {
            return Err(ClientRewriteError(format!(
                "oj: server function {} in {rel}: createServerFn must be called with a \"handler\" property!",
                f.name
            )));
        };
        edits.push((
            arg_start,
            arg_end,
            format!("{}({:?})", caller.stub(), ids.of(rel, &f.handler)),
        ));
        if matches!(caller, Caller::Client) {
            for &(start, end) in &f.stripped_links {
                edits.push((start, end, String::new()));
            }
        }
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = code.to_string();
    let mut step = Vec::with_capacity(edits.len());
    for (start, end, text) in edits {
        let lines = code[start..end].matches('\n').count();
        step.push(crate::dce::Replaced {
            start,
            end,
            len: text.len() + lines,
            moved: Vec::new(),
        });
        out.replace_range(start..end, &format!("{text}{}", "\n".repeat(lines)));
    }
    let mut map = crate::dce::EditMap::default();
    map.push(step);
    // Start's compiler then runs its dead-code pass over the module: what only
    // the handler or a validator used (an import of
    // `@tanstack/react-start/server`, a helper) leaves the client with them.
    let out = crate::env_fns::drop_dead_bindings(code, out, rel, &map);
    // After the directive prologue (or a hashbang), on its line: the rewrite
    // must not shift source lines, nor turn `"use client"` into a statement.
    let at = prologue_end(&parsed.program, code);
    let sep = prologue_sep(&parsed.program, code, at);
    Ok(Some(format!(
        "{}{sep}import {{ {} }} from \"{}\"; {}",
        &out[..at],
        caller.stub(),
        caller.import(),
        &out[at..]
    )))
}

fn prologue_end(program: &Program, code: &str) -> usize {
    if let Some(last) = program.directives.last() {
        return last.span.end as usize;
    }
    if code.starts_with("#!") {
        return code.find('\n').map_or(code.len(), |i| i + 1);
    }
    0
}

/// What goes between the prologue ending at `at` and the import written
/// there: `;` when the last directive has none, as the compiler keeps the
/// directive a statement of its own (`'use client'` then a newline, with
/// the import on the directive's line, would read `'use client' import`);
/// a space after a directive that ends in one; nothing at a line's start.
fn prologue_sep(program: &Program, code: &str, at: usize) -> &'static str {
    if !program.directives.is_empty() && !crate::dce::directives_end_safe(code, &program.directives)
    {
        "; "
    } else if at > 0 && !code[..at].ends_with('\n') {
        " "
    } else {
        ""
    }
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> Option<usize> {
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 >= bytes.len() {
                return None;
            }
            i += 2;
            continue;
        }
        return if i < bytes.len() { Some(i) } else { None };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The module's own chains: no other module to import a builder from.
    fn find_server_fns(code: &str, path: &str) -> Vec<ServerFn> {
        super::find_server_fns(code, path, &())
    }

    fn rewrite_client(code: &str, rel: &str) -> Result<Option<String>, ClientRewriteError> {
        super::rewrite_client(code, rel, &())
    }

    fn rewrite_server(code: &str, rel: &str) -> Option<String> {
        super::rewrite_server(code, rel, &())
    }

    fn provider(code: &str, rel: &str) -> String {
        super::rewrite_server_provider(code, rel, &())
            .expect("rewrites")
            .expect("has a server fn")
    }

    fn ssr(code: &str, rel: &str) -> String {
        super::rewrite_ssr_caller(code, rel, &())
            .expect("rewrites")
            .expect("has a server fn")
    }

    // Start's provider output for this module (`?tss-serverfn-split`): the
    // exports go local (`safeRemoveExports` unwraps function, class and
    // variable exports, drops export lists, keeps `export enum E` and
    // `export * as ns`), the handler call's arguments become the sibling and
    // the handler (`"extra"` and `"more"` gone), and its dead-code pass runs
    // with the candidates found before the edit, so `Route`, `Comp` and
    // `createFileRoute` go while `const unused = sideEffect();` and `selfRec`
    // stay:
    //   import { createServerRpc } from '@tanstack/react-start/server-rpc';
    //   import { createServerFn } from "@tanstack/react-start";
    //   const unused = sideEffect();
    //   function selfRec() {
    //     return selfRec();
    //   }
    //   export enum E {
    //     A,
    //   }
    //   export * as ns from "./other";
    //   const fn_createServerFn_handler = createServerRpc({
    //     id: "..",
    //     name: "fn",
    //     filename: "src/provider.ts"
    //   }, opts => fn.__executeServer(opts));
    //   const fn = createServerFn().handler(fn_createServerFn_handler, async () => 1);
    //   export { fn_createServerFn_handler };
    #[test]
    fn the_provider_keeps_what_start_keeps_and_passes_the_handler_alone() {
        let code = "import { createServerFn } from \"@tanstack/react-start\";\nimport { createFileRoute } from \"@tanstack/react-router\";\nconst unused = sideEffect();\nfunction selfRec() { return selfRec(); }\nexport enum E { A }\nexport * as ns from \"./other\";\nexport { a, b } from \"./x\";\nexport default function Comp() { return 1 }\nexport const Route = createFileRoute(\"/\")({ component: Comp });\nexport const fn = createServerFn().handler(async () => 1, \"extra\",\n  \"more\");\n";
        let rel = "src/provider.ts";
        let out = provider(code, rel);
        for kept in [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "const unused = sideEffect();",
            "function selfRec() { return selfRec(); }",
            "export enum E { A }",
            "export * as ns from \"./other\";",
            // The dropped `"more"` line's newline pads the call, keeping lines.
            "const fn = createServerFn().handler(fn_createServerFn_handler, async () => 1\n);",
        ] {
            assert!(out.contains(kept), "{kept}:\n{out}");
        }
        for gone in [
            "createFileRoute",
            "Comp",
            "Route",
            "export { a, b }",
            "\"extra\"",
            "\"more\"",
        ] {
            assert!(!out.contains(gone), "{gone}:\n{out}");
        }
        assert!(
            out.ends_with("\nexport { fn_createServerFn_handler };\n"),
            "{out}"
        );
        assert_eq!(out.lines().count(), code.lines().count() + 2, "{out}");
        parses(&out, rel);
    }

    /// Start's build splits a server module in two: the provider
    /// (`?tss-serverfn-split`) keeps the handlers, exported under their
    /// sibling names alone, and the caller the module's own exports with
    /// `createSsrRpc(id)` where the handlers were.
    #[test]
    fn a_build_splits_a_server_module_into_provider_and_ssr_caller() {
        let code = [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "export const helper = 1;",
            "export const a = createServerFn().inputValidator((d: string) => d).handler(async () => \"a-secret\");",
            "const b = createServerFn().handler(async () => \"b-secret\");",
            "export { b };",
            "export default function Page() { return a(); }",
            "",
        ]
        .join("\n");
        let rel = "src/abc.ts";
        let out = provider(&code, rel);
        assert!(
            out.starts_with(
                "import { createServerRpc } from \"@tanstack/react-start/server-rpc\"; "
            ),
            "{out}"
        );
        assert!(
            !out.contains("helper"),
            "an export nothing reads goes with its export: {out}"
        );
        assert!(
            out.contains("const a_createServerFn_handler = createServerRpc({ id: "),
            "{out}"
        );
        assert!(out.contains("const a = createServerFn().inputValidator((d: string) => d).handler(a_createServerFn_handler, async () => \"a-secret\");"), "{out}");
        assert!(
            !out.contains("function Page"),
            "a default export nothing reads goes: {out}"
        );
        assert!(!out.contains("export { b };"), "an export list goes: {out}");
        assert!(
            out.ends_with("\nexport { a_createServerFn_handler, b_createServerFn_handler };\n"),
            "{out}"
        );
        parses(&out, rel);

        let out = ssr(&code, rel);
        assert!(
            out.starts_with("import { createSsrRpc } from \"@tanstack/react-start/ssr-rpc\"; "),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                ".inputValidator((d: string) => d).handler(createSsrRpc({:?}));",
                server_fn_id(rel, "a")
            )),
            "the validator stays, the handler is the stub: {out}"
        );
        assert!(
            out.contains(&format!(
                "const b = createServerFn().handler(createSsrRpc({:?}));",
                server_fn_id(rel, "b")
            )),
            "{out}"
        );
        assert!(!out.contains("secret"), "no handler body: {out}");
        assert!(
            out.contains("export const helper = 1;") && out.contains("export { b };"),
            "the module's exports stay: {out}"
        );
        parses(&out, rel);
    }

    const CLIENT_IMPORT: &str =
        "import { createClientRpc } from \"@tanstack/react-start/client-rpc\"; ";

    /// The factory's import, which every server-function module has: the
    /// name alone is no factory (see `Module::kind_of_name`).
    const IMPORT_LINE: &str = "import { createServerFn } from \"@tanstack/react-start\";";
    const IMPORT: &str = "import { createServerFn } from \"@tanstack/react-start\";\n";

    fn client(code: &str, rel: &str) -> String {
        rewrite_client(code, rel)
            .expect("rewrites")
            .expect("has a server fn")
    }

    fn rpc(rel: &str, name: &str) -> String {
        format!("createClientRpc({:?})", server_fn_id(rel, name))
    }

    /// The client output must still parse as a module.
    fn parses(out: &str, rel: &str) {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, out, SourceType::from_path(rel).unwrap()).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "{:?}\n{out}",
            parsed.diagnostics
        );
    }

    fn lines(s: &str) -> usize {
        s.split('\n').count()
    }

    #[test]
    /// Start's build id, byte for byte: `crypto.createHash("sha256")
    /// .update("src/a.ts--fn_createServerFn_handler").digest("hex")` in Node.
    fn ids_match_starts_build_compiler() {
        assert_eq!(
            server_fn_id("src/a.ts", "fn"),
            "4b207f3574b43104400e700f332ee8ee151a07a49b4beb52af08ada389b98aeb"
        );
    }

    /// Start 1.171's dev id, byte for byte: `Buffer.from(JSON.stringify({ file:
    /// "/src/server/data.ts?tss-serverfn-split", export:
    /// "getB_createServerFn_handler" })).toString("base64url")` in Node.
    #[test]
    fn vite_dev_ids_match_starts_dev_compiler() {
        assert_eq!(
            vite_dev_server_fn_id("src/server/data.ts", "getB"),
            "eyJmaWxlIjoiL3NyYy9zZXJ2ZXIvZGF0YS50cz90c3Mtc2VydmVyZm4tc3BsaXQiLCJleHBvcnQiOiJnZXRCX2NyZWF0ZVNlcnZlckZuX2hhbmRsZXIifQ"
        );
    }

    // The shape that blanked a preview under the first, textual finder: a
    // comment inside the handler with an unbalanced `)`, where a paren count
    // ended the handler. The handler's span is the parser's, so the whole
    // body goes, comment and all.
    #[test]
    fn a_handler_with_an_unbalanced_paren_in_a_comment_is_replaced_whole() {
        let code = [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "export const saveKey = createServerFn({ method: \"POST\" })",
            "  .handler(async ({ data }) => {",
            "    // 1) chave já gravada localmente para este ambiente",
            "    /* 2) senão, grava :) */",
            "    return data;",
            "  });",
            "export const after = 1;",
            "",
        ]
        .join("\n");
        let rel = "src/qitech.functions.ts";
        let out = client(&code, rel);
        assert!(out.starts_with(CLIENT_IMPORT), "{out}");
        assert!(
            out.contains(&format!(".handler({}\n\n\n\n);", rpc(rel, "saveKey"))),
            "{out}"
        );
        for gone in ["chave", "grava", "return data"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        assert!(out.contains("export const after = 1;"));
        assert_eq!(lines(&out), lines(&code));
        parses(&out, rel);
    }

    // Start's compiler runs its dead-code pass after the rewrite: an import
    // or helper only the handler or a validator used leaves the client, so
    // the client never imports `@tanstack/react-start/server` (which import
    // protection denies there). What the rest of the module uses, and an
    // import that was unused to begin with, stay.
    #[test]
    fn what_only_the_handler_used_leaves_the_client() {
        let code = [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "import { getRequest, setResponseStatus } from \"@tanstack/react-start/server\";",
            "import { z } from \"zod\";",
            "import { shared } from \"./shared\";",
            "import { untouched } from \"./untouched\";",
            "const secretHeader = () => getRequest()?.headers.get(\"x-secret\");",
            "export const ask = createServerFn({ method: \"POST\" })",
            "  .inputValidator(z.object({ q: z.string() }))",
            "  .handler(async ({ data }) => {",
            "    setResponseStatus(200);",
            "    return shared(data.q) + secretHeader();",
            "  });",
            "export const label = shared(\"label\");",
            "",
        ]
        .join("\n");
        let rel = "src/lib/ask.functions.ts";
        let out = client(&code, rel);
        for gone in [
            "@tanstack/react-start/server",
            "secretHeader",
            "zod",
            "getRequest",
        ] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        for kept in [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "import { shared } from \"./shared\";",
            "import { untouched } from \"./untouched\";",
            "export const label = shared(\"label\");",
        ] {
            assert!(out.contains(kept), "{kept} is gone:\n{out}");
        }
        assert_eq!(lines(&out), lines(&code));
        parses(&out, rel);
    }

    // Review of the dead-code pass: a recursive helper and a destructured
    // binding that only the handler used leave the client with it, as
    // babel-dead-code-elimination drops them (findRemovableBindings, the
    // pattern visitors), so the server entry is never imported there.
    #[test]
    fn a_recursive_or_destructured_helper_only_the_handler_used_leaves_the_client() {
        let code = [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "import * as S from \"@tanstack/react-start/server\";",
            "const { getRequest } = S;",
            "function hdr(n: string, d = 0): string | null {",
            "  return d > 2 ? null : getRequest()?.headers.get(n) ?? hdr(n, d + 1);",
            "}",
            "export const ask = createServerFn().handler(async () => hdr(\"x\"));",
            "",
        ]
        .join("\n");
        let rel = "src/lib/ask.functions.ts";
        let out = client(&code, rel);
        for gone in ["@tanstack/react-start/server", "getRequest", "hdr"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        assert_eq!(lines(&out), lines(&code));
        parses(&out, rel);
    }

    // Brackets inside strings, templates and regex literals are the handler's
    // own: its span covers them.
    #[test]
    fn brackets_in_strings_templates_and_regexes_are_part_of_the_handler() {
        let code = [
            IMPORT_LINE,
            "export const run = createServerFn()",
            "  .handler(async () => {",
            "    const a = \")((\";",
            "    const b = `x ${f(')')} )`;",
            "    if (/^[)]+\\)/.test(a)) return b;",
            "    return a;",
            "  });",
            "",
        ]
        .join("\n");
        let out = client(&code, "src/run.ts");
        assert!(
            out.contains(&format!(".handler({}", rpc("src/run.ts", "run"))),
            "{out}"
        );
        assert!(!out.contains("return a") && !out.contains(")(("), "{out}");
        parses(&out, "src/run.ts");
    }

    // A `/` right after a template literal divides. The first finder read it
    // as a regex start and lost the chain, so the function went unregistered
    // on the server and in the resolver; the parser knows the difference.
    #[test]
    fn a_division_after_a_template_literal_in_a_validator_keeps_the_chain() {
        let code = [
            IMPORT_LINE,
            "export const half = createServerFn({ method: `GET` })",
            "  .inputValidator((n: number) => `${n}`.length / 2)",
            "  .handler(async ({ data }) => data);",
            "",
        ]
        .join("\n");
        let found: Vec<String> = find_server_fns(&code, "src/half.ts")
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(found, ["half"]);
        // A division right after an opener.
        let code = code.replace("`${n}`.length / 2", "(`4`/2) * n");
        let found: Vec<String> = find_server_fns(&code, "src/half.ts")
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(found, ["half"], "a division right after the template");
    }

    // handleCreateServerFn replaces only handlerFnPath, the first argument.
    #[test]
    fn only_the_first_handler_argument_becomes_the_stub() {
        let out = client(
            &format!("{IMPORT}export const x = createServerFn().handler(async () => 1, extra);"),
            "src/x.ts",
        );
        assert!(
            out.ends_with(&format!(".handler({}, extra);", rpc("src/x.ts", "x"))),
            "{out}"
        );
    }

    #[test]
    fn validator_and_middleware_chains_find_their_handler() {
        let code = [
            IMPORT_LINE,
            "export const getUser = createServerFn({",
            "  method: \"GET\",",
            "})",
            "  .middleware([auth]) // trailing ) comment",
            "  .validator((s) => {",
            "    if (!/^[(]/.test(s.name) && s.label !== \")((\") return s;",
            "    throw new Error(`bad ${s.name}; (unbalanced`);",
            "  })",
            "  .handler(async ({ data }) => data);",
            "",
        ]
        .join("\n");
        let names: Vec<_> = find_server_fns(&code, "src/user.ts")
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["getUser"]);
        let out = client(&code, "src/user.ts");
        assert!(
            out.contains(&format!(".handler({});", rpc("src/user.ts", "getUser"))),
            "{out}"
        );
        // stripMethodCall: the validator never reaches the browser.
        assert!(
            !out.contains("validator") && !out.contains("unbalanced"),
            "{out}"
        );
        assert!(out.contains(".middleware([auth])"), "{out}");
        assert_eq!(lines(&out), lines(&code));
        parses(&out, "src/user.ts");
    }

    #[test]
    fn input_validator_is_stripped_like_validator() {
        let code = format!(
            "{IMPORT}export const v = createServerFn().inputValidator((d) => d).handler(async () => 1);\n"
        );
        let out = client(&code, "src/v.ts");
        assert!(
            out.contains(&format!(
                "createServerFn().handler({});",
                rpc("src/v.ts", "v")
            )),
            "{out}"
        );
    }

    // Start's compiler resolves `factory` through its binding to the call
    // that made it a Builder (`resolveIdentifierKind`), so `factory.handler(..)`
    // is a server function named after its own variable, on both sides; the
    // factory variable itself is not one.
    #[test]
    fn a_factory_held_in_a_variable_is_resolved_on_both_sides() {
        let split = &format!("{IMPORT}const factory = createServerFn({{ method: \"POST\" }});\nexport const doIt = factory.handler(async () => 1);\n");
        let names = |code: &str| -> Vec<String> {
            find_server_fns(code, "src/split.ts")
                .into_iter()
                .map(|f| f.name)
                .collect()
        };
        assert_eq!(names(split), ["doIt"]);
        let out = client(split, "src/split.ts");
        assert!(
            out.contains(&format!(
                "factory.handler({});",
                rpc("src/split.ts", "doIt")
            )),
            "{out}"
        );
        let server = rewrite_server(split, "src/split.ts").unwrap();
        assert!(
            server.contains("export const doIt_createServerFn_handler = createServerRpc("),
            "{server}"
        );
        assert!(
            server.contains("factory.handler(doIt_createServerFn_handler, async () => 1)"),
            "{server}"
        );
        assert!(
            !server.contains("factory_createServerFn_handler"),
            "{server}"
        );
        let asi = &format!("{IMPORT}const factory = createServerFn({{ method: \"POST\" }})\nexport const doIt = factory.handler(async () => 1)\n");
        assert_eq!(names(asi), ["doIt"]);

        // A chain through two variables, declared after their use. The
        // compiler's method-chain walk stops at the variable, so a validator
        // link on the way stays, as it does in Start.
        let chained = &format!("{IMPORT}export const doIt = checked.handler(async () => 1);\nconst checked = factory.validator((d) => d);\nconst factory = createServerFn();\n");
        assert_eq!(names(chained), ["doIt"]);
        let out = client(chained, "src/chained.ts");
        assert!(
            out.contains(&format!(
                "checked.handler({});",
                rpc("src/chained.ts", "doIt")
            )),
            "{out}"
        );
        assert!(
            out.contains("const checked = factory.validator((d) => d);"),
            "{out}"
        );

        let mixed = &format!("{IMPORT}const factory = createServerFn({{ method: \"POST\" }});\nexport const real = createServerFn({{ method: \"GET\" }}).handler(async () => 2);\nexport const viaFactory = factory.handler(async () => 3);\n");
        assert_eq!(names(mixed), ["real", "viaFactory"]);
        let server = rewrite_server(mixed, "src/mixed.ts").unwrap();
        assert!(server.contains(".handler(real_createServerFn_handler, async () => 2)"));
        assert!(server.contains(".handler(viaFactory_createServerFn_handler, async () => 3)"));
    }

    // Start's compiler finds a candidate in any variable declaration
    // (`t.isVariableDeclaration`, whatever its kind), and names the function
    // after the declarator's identifier, type annotation and all. The
    // textual finder knew `const NAME =` only, so these shipped their
    // handlers, and the server import inside, to the browser.
    #[test]
    fn a_type_annotated_declaration_is_a_server_fn() {
        let code = [
            "import { createServerFn, type ServerFn } from \"@tanstack/react-start\";",
            "type Input = { q: string };",
            "export const plan: ServerFn<Input> = createServerFn({ method: \"POST\" })",
            "  .inputValidator((d: Input) => d)",
            "  .handler(async ({ data }) => {",
            "    const { gate } = await import(\"./ai-gate.server\");",
            "    return gate(data.q);",
            "  });",
            "",
        ]
        .join("\n");
        let rel = "src/lib/plan.functions.ts";
        let names: Vec<_> = find_server_fns(&code, rel)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["plan"]);
        let out = client(&code, rel);
        assert!(
            out.contains(&format!(
                "export const plan: ServerFn<Input> = createServerFn({{ method: \"POST\" }})\n\n  .handler({}",
                rpc(rel, "plan")
            )),
            "{out}"
        );
        for gone in ["ai-gate.server", "gate(", "inputValidator"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        assert_eq!(lines(&out), lines(&code));
        parses(&out, rel);
        let server = rewrite_server(&code, rel).unwrap();
        assert!(
            server.contains("export const plan_createServerFn_handler = createServerRpc("),
            "{server}"
        );
        assert!(
            server.contains(".handler(plan_createServerFn_handler, async ({ data }) => {"),
            "{server}"
        );
        assert_eq!(lines(&server), lines(&code));
    }

    #[test]
    fn let_var_and_unexported_declarations_are_server_fns() {
        let code = [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "export let a = createServerFn().handler(async () => \"a-secret\");",
            "var b = createServerFn().handler(async () => \"b-secret\");",
            "const c = createServerFn().handler(async () => \"c-secret\");",
            "export const call = () => Promise.all([a(), b(), c()]);",
            "",
        ]
        .join("\n");
        let rel = "src/abc.ts";
        let names: Vec<_> = find_server_fns(&code, rel)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a", "b", "c"]);
        let out = client(&code, rel);
        for name in ["a", "b", "c"] {
            assert!(
                out.contains(&format!(".handler({});", rpc(rel, name))),
                "{out}"
            );
            assert!(!out.contains(&format!("{name}-secret")), "{out}");
        }
        parses(&out, rel);
        let server = rewrite_server(&code, rel).unwrap();
        assert!(
            server.contains("export const b_createServerFn_handler = createServerRpc({ id: \"8ad150d11648c88f59524e2900801270a15b00e264896493383d83ab8f5b4f92\", name: \"b\", filename: \"src/abc.ts\" }, (opts) => b.__executeServer(opts)); var b = createServerFn().handler(b_createServerFn_handler, async () => \"b-secret\");"),
            "{server}"
        );
        assert!(
            server.contains("export let a = createServerFn().handler(a_createServerFn_handler, "),
            "{server}"
        );
        assert!(
            server.contains("const c = createServerFn().handler(c_createServerFn_handler, "),
            "{server}"
        );
    }

    // Start's `handleCreateServerFn` takes the function's name from the
    // declarator the `.handler(..)` call initializes
    // (`getVariableDeclaratorForExpressionPath`) and has none for a property
    // or a `return`; its fast scan over the module's declarations never
    // reaches them. Neither side treats them as server functions, so the
    // client and the server agree.
    #[test]
    fn a_handler_in_an_object_literal_or_a_return_is_not_one() {
        let shapes = [
            "export const api = { plan: createServerFn().handler(async () => 1) };\n",
            "function make() { return createServerFn().handler(async () => 1); }\nexport const made = make();\n",
            "export const make = () => createServerFn().handler(async () => 1);\n",
            "export const x = createServerFn().handler(async () => 1).extra();\n",
        ];
        for shape in shapes {
            let code =
                format!("import {{ createServerFn }} from \"@tanstack/react-start\";\n{shape}");
            assert!(find_server_fns(&code, "src/o.ts").is_empty(), "{shape}");
            assert_eq!(rewrite_client(&code, "src/o.ts"), Ok(None), "{shape}");
            assert_eq!(rewrite_server(&code, "src/o.ts"), None, "{shape}");
        }
    }

    // The compiler knows the factory through the import binding
    // (`resolveImportKind`), whatever the module calls it, and through a
    // namespace import's member (`resolveCalleeKind`).
    #[test]
    fn the_factory_under_another_name_or_a_namespace_is_resolved() {
        let renamed = [
            "import { createServerFn as fn } from \"@tanstack/react-start\";",
            "export const a = fn({ method: \"POST\" }).handler(async () => \"a-secret\");",
            "",
        ]
        .join("\n");
        let out = client(&renamed, "src/r.ts");
        assert!(
            out.contains(&format!(
                "fn({{ method: \"POST\" }}).handler({});",
                rpc("src/r.ts", "a")
            )),
            "{out}"
        );
        assert!(!out.contains("a-secret"), "{out}");
        assert!(rewrite_server(&renamed, "src/r.ts")
            .unwrap()
            .contains("fn({ method: \"POST\" }).handler(a_createServerFn_handler, "),);

        let namespace = [
            "import * as start from \"@tanstack/react-start\";",
            "export const b = start.createServerFn().validator((d) => d).handler(async () => \"b-secret\");",
            "",
        ]
        .join("\n");
        let out = client(&namespace, "src/n.ts");
        assert!(
            out.contains(&format!(
                "start.createServerFn().handler({});",
                rpc("src/n.ts", "b")
            )),
            "{out}"
        );
        assert!(!out.contains("b-secret"), "{out}");
        assert!(rewrite_server(&namespace, "src/n.ts").unwrap().contains(
            "start.createServerFn().validator((d) => d).handler(b_createServerFn_handler, "
        ),);

        // Another namespace's member of that name is not the factory, nor is
        // an unrelated import called `fn`.
        let other = "import * as mine from \"./mine\";\nimport { fn } from \"./fn\";\nexport const c = mine.other().handler(async () => 1);\nexport const d = fn().handler(async () => 2);\n";
        assert!(find_server_fns(other, "src/m.ts").is_empty());
    }

    // `unwrapExpression`: TypeScript's `as`, `satisfies`, `!` and parentheses
    // around the chain are looked through, and a type argument on the
    // handler call keeps the edit on its first argument.
    #[test]
    fn ts_wrappers_around_the_chain_are_looked_through() {
        let code = [
            "import { createServerFn } from \"@tanstack/react-start\";",
            "export const a = createServerFn().handler(async () => \"a-secret\") as unknown as Fn;",
            "export const b = (createServerFn().validator((d) => d)).handler(async () => \"b-secret\") satisfies Fn;",
            "export const c = createServerFn().handler<Ctx>(async () => \"c-secret\")!;",
            "",
        ]
        .join("\n");
        let rel = "src/w.ts";
        let names: Vec<_> = find_server_fns(&code, rel)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a", "b", "c"]);
        let out = client(&code, rel);
        assert!(
            out.contains(&format!(
                "createServerFn().handler({}) as unknown as Fn;",
                rpc(rel, "a")
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "(createServerFn()).handler({}) satisfies Fn;",
                rpc(rel, "b")
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "createServerFn().handler<Ctx>({})!;",
                rpc(rel, "c")
            )),
            "{out}"
        );
        assert!(!out.contains("-secret"), "{out}");
        parses(&out, rel);
        let server = rewrite_server(&code, rel).unwrap();
        assert!(
            server.contains(".handler<Ctx>(c_createServerFn_handler, async () => \"c-secret\")!;"),
            "{server}"
        );
    }

    // Start's `resolveExprKind`: a call whose callee is the root or a
    // builder is a builder, so a factory held in a variable is called like
    // the factory. Its compiler's client output for the probe (ids for
    // `/test/src/p10_called_builder.ts`):
    //   const withAuth = createServerFn().middleware([mw]);
    //   export const x = withAuth().handler(createClientRpc("c4a36134…"));
    //   const deeper = withAuth().middleware([mw]);
    //   export const w = deeper().handler(createClientRpc("21a31832…"));
    // and the provider grows `x_createServerFn_handler` and
    // `w_createServerFn_handler`. oj left both as written, their handlers
    // bound for the browser.
    #[test]
    fn a_called_builder_is_a_builder() {
        let code = format!("{IMPORT}import {{ createMiddleware }} from \"@tanstack/react-start\";\nconst mw = createMiddleware({{ type: 'function' }}).server(({{ next }}) => next());\nconst withAuth = createServerFn().middleware([mw]);\nexport const x = withAuth().handler(() => 'x');\nconst deeper = withAuth().middleware([mw]);\nexport const w = deeper().handler(() => 'w');\n");
        let names: Vec<String> = find_server_fns(&code, "src/b.ts")
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["x", "w"]);
        let out = client(&code, "src/b.ts");
        assert!(
            out.contains(&format!("withAuth().handler({});", rpc("src/b.ts", "x"))),
            "{out}"
        );
        assert!(
            out.contains(&format!("deeper().handler({});", rpc("src/b.ts", "w"))),
            "{out}"
        );
        assert!(!out.contains("'x'") && !out.contains("'w'"), "{out}");
        let server = provider(&code, "src/b.ts");
        assert!(
            server.contains("withAuth().handler(x_createServerFn_handler, () => 'x')"),
            "{server}"
        );
        assert!(
            server.contains("deeper().handler(w_createServerFn_handler, () => 'w')"),
            "{server}"
        );
    }

    // The compiler resolves a name through its binding, not by its spelling:
    // a module's own `function createServerFn()` is no factory. Start leaves
    // this module alone (`no-transform` on every side); with the factory
    // imported as `real` beside it, only `realFn` compiles, and the provider
    // (its exports made local) drops the function and `local` as unread:
    //   import { createServerFn as real } from '@tanstack/react-start';
    //   const realFn_createServerFn_handler = createServerRpc({ … });
    //   const realFn = real().handler(realFn_createServerFn_handler, () => 'real');
    //   export { realFn_createServerFn_handler };
    #[test]
    fn a_local_declaration_named_like_the_factory_is_not_it() {
        let local = "function createServerFn() {\n  return { handler: (f: any) => f }\n}\nexport const local = createServerFn().handler(() => 'not a server fn')\n";
        assert!(find_server_fns(local, "src/l.ts").is_empty());
        assert_eq!(rewrite_client(local, "src/l.ts").unwrap(), None);
        assert_eq!(
            super::rewrite_server_provider(local, "src/l.ts", &()).unwrap(),
            None
        );
        let both = format!("import {{ createServerFn as real }} from '@tanstack/react-start'\n{local}export const realFn = real().handler(() => 'real')\n");
        let names: Vec<String> = find_server_fns(&both, "src/l.ts")
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["realFn"]);
        let out = client(&both, "src/l.ts");
        assert!(
            out.contains("export const local = createServerFn().handler(() => 'not a server fn')"),
            "{out}"
        );
        assert!(
            out.contains(&format!("real().handler({})", rpc("src/l.ts", "realFn"))),
            "{out}"
        );
        let server = provider(&both, "src/l.ts");
        assert!(
            !server.contains("function createServerFn") && !server.contains("local"),
            "{server}"
        );
        assert!(
            server.contains("real().handler(realFn_createServerFn_handler, () => 'real')"),
            "{server}"
        );
    }

    #[test]
    fn a_commented_out_server_fn_is_not_one() {
        let code =
            "// export const old = createServerFn().handler(async () => 1);\nexport const y = 2;\n";
        assert!(find_server_fns(code, "src/y.ts").is_empty());
        assert_eq!(rewrite_client(code, "src/y.ts"), Ok(None));
    }

    #[test]
    fn the_server_rewrite_adds_the_provider_export_without_lines() {
        let code = "import { createServerFn } from \"@tanstack/react-start\";\nexport const getGreeting = createServerFn({ method: \"GET\" }).handler(async () => \"hi\");\n";
        let out = rewrite_server(code, "src/server/data.ts").unwrap();
        let id = server_fn_id("src/server/data.ts", "getGreeting");
        assert!(out
            .starts_with("import { createServerRpc } from \"@tanstack/react-start/server-rpc\"; "));
        assert!(
            out.contains(&format!(
                "export const getGreeting_createServerFn_handler = createServerRpc({{ id: \"{id}\", name: \"getGreeting\", filename: \"src/server/data.ts\" }}, (opts) => getGreeting.__executeServer(opts)); "
            )),
            "{out}"
        );
        assert!(out.contains(".handler(getGreeting_createServerFn_handler, async () => \"hi\")"));
        assert_eq!(lines(&out), lines(code));
    }

    #[test]
    fn adjacent_server_fns_rewrite_independently() {
        let code = &format!("{IMPORT}export const a = createServerFn({{ method: \"GET\" }}).handler(async () => 1);\nexport const b = createServerFn({{ method: \"POST\" }}).handler(async () => 2);\n");
        let out = rewrite_server(code, "src/two.ts").unwrap();
        for name in ["a", "b"] {
            let id = server_fn_id("src/two.ts", name);
            assert!(
                out.contains(&format!(
                    "export const {name}_createServerFn_handler = createServerRpc({{ id: \"{id}\""
                )),
                "{out}"
            );
        }
        assert!(out.contains(".handler(a_createServerFn_handler, async () => 1)"));
        assert!(out.contains(".handler(b_createServerFn_handler, async () => 2)"));
        assert_eq!(lines(&out), lines(code));
        let client_out = client(code, "src/two.ts");
        assert!(client_out.contains(&rpc("src/two.ts", "a")));
        assert!(client_out.contains(&rpc("src/two.ts", "b")));
    }

    #[test]
    fn the_server_rewrite_keeps_a_commented_handler_body_intact() {
        let code = format!(
            "{IMPORT}export const k = createServerFn().handler(async () => {{\n  // 1) chave\n  return 1;\n}});\n"
        );
        let out = rewrite_server(&code, "src/k.ts").unwrap();
        assert!(
            out.contains(
                ".handler(k_createServerFn_handler, async () => {\n  // 1) chave\n  return 1;\n});"
            ),
            "{out}"
        );
    }

    #[test]
    fn modules_without_a_server_fn_pass_through() {
        assert_eq!(rewrite_client("export const x = 1;", "src/x.ts"), Ok(None));
        assert_eq!(rewrite_server("export const x = 1;", "src/x.ts"), None);
    }

    // A regex after a keyword, a `(` in JSX text: the first finder could not
    // delimit these bodies and shipped the handler to the browser. The
    // handler's span covers them.
    #[test]
    fn handler_bodies_with_a_keyword_regex_or_jsx_parens_are_replaced() {
        let cases = [
            (
                "src/re.ts",
                "re",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport const re = createServerFn().handler(async () => {\n  return /\\)/.test(\"x\");\n});\n",
            ),
            (
                "src/th.ts",
                "th",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport const th = createServerFn().handler(async ({ data }) => {\n  if (data) throw /x\\(/;\n  return 1;\n});\n",
            ),
            (
                "src/jsx.tsx",
                "jsx",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport const jsx = createServerFn().handler(async () => {\n  return <p>(note</p>;\n});\n",
            ),
        ];
        for (rel, name, code) in cases {
            let out = client(code, rel);
            assert!(
                out.contains(&format!(".handler({}", rpc(rel, name))),
                "{out}"
            );
            for gone in ["return", "throw", "<p>"] {
                assert!(!out.contains(gone), "{gone} left in:\n{out}");
            }
            assert_eq!(lines(&out), lines(code), "{out}");
        }
    }

    // TanStack unshifts its import into the program body, after the directives.
    #[test]
    fn the_import_lands_after_the_directive_prologue_on_its_line() {
        let code = &format!(
            "\"use client\";\n{IMPORT}export const d = createServerFn().handler(async () => 1);\n"
        );
        let out = client(code, "src/d.ts");
        assert!(
            out.starts_with(&format!("\"use client\"; {CLIENT_IMPORT}")),
            "{out}"
        );
        assert_eq!(lines(&out), lines(code));
        let hashbang = format!(
            "#!/usr/bin/env node\n{IMPORT}export const h = createServerFn().handler(async () => 1);\n"
        );
        let out = client(&hashbang, "src/h.ts");
        assert!(
            out.starts_with(&format!("#!/usr/bin/env node\n{CLIENT_IMPORT}")),
            "{out}"
        );
    }

    // Never left in place: an unrewritten server fn would ship its handler.
    // Start throws `createServerFn must be called with a "handler"
    // property!` on every side (verified with its compiler on `export const
    // empty = createServerFn().handler()` as the client, the ssr caller and
    // the provider).
    #[test]
    fn a_server_fn_the_client_rewrite_cannot_handle_fails_loudly() {
        let code = format!("{IMPORT}export const e = createServerFn().handler();\n");
        for err in [
            rewrite_client(&code, "src/e.ts").unwrap_err(),
            super::rewrite_server_provider(&code, "src/e.ts", &()).unwrap_err(),
            super::rewrite_ssr_caller(&code, "src/e.ts", &()).unwrap_err(),
        ] {
            assert!(
                err.0.contains(
                    "server function e in src/e.ts: createServerFn must be called with a \"handler\" property!"
                ),
                "{err}"
            );
        }
    }

    // Byte offsets, not UTF-16: a multi-byte character before the handler
    // must not shift the matched call.
    #[test]
    fn multi_byte_source_before_the_handler_keeps_the_edit_aligned() {
        let code = format!(
            "{IMPORT}// ação — 🚀\nexport const u = createServerFn().handler(async () => \"é\");\n"
        );
        let out = client(&code, "src/u.ts");
        assert!(
            out.contains(&format!(".handler({});", rpc("src/u.ts", "u"))),
            "{out}"
        );
        parses(&out, "src/u.ts");
    }

    /// The app's modules by path, a relative specifier resolved as a `.ts`
    /// file next to the importer.
    struct MapModules(Vec<(String, String)>);

    fn map_modules(modules: &[(&str, &str)]) -> MapModules {
        MapModules(
            modules
                .iter()
                .map(|(path, code)| (path.to_string(), code.to_string()))
                .collect(),
        )
    }

    impl Modules for MapModules {
        fn read(&self, from: &str, specifier: &str) -> Option<(String, String)> {
            if !specifier.starts_with('.') {
                return None;
            }
            let dir = Path::new(from).parent()?;
            let path = format!("{}.ts", slash(&normalize(&dir.join(specifier))));
            self.0
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(p, code)| (p.to_string(), code.to_string()))
        }
    }

    /// `f`'s result, or a failure when it has not returned after `limit`: a
    /// resolution that never ends would otherwise hang the test run as it
    /// hangs a dev server's startup.
    fn returns_within<T: Send + 'static>(
        limit: std::time::Duration,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(limit)
            .unwrap_or_else(|_| panic!("find_server_fns did not return within {limit:?}"))
    }

    // Start's compiler follows an import to the binding that made it a
    // Builder (`resolveImportKind`, `findExportInModule` through `export {}`
    // and `export * from`), and reads a module for `.handler(` alone
    // (`KindDetectionPatterns.ServerFn`), so a server function whose builder
    // another module exports is one, named after its own variable, on both
    // sides. The builder's module declares none.
    #[test]
    fn a_builder_another_module_exports_is_resolved_on_both_sides() {
        let modules = map_modules(&[
            (
                "src/lib/base.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn({ method: \"POST\" }).middleware([]);\nconst guarded = base.validator((d: unknown) => d);\nexport { guarded as checked };\nexport const done = base.handler(async () => 1);\n",
            ),
            (
                "src/lib/again.ts",
                "export { base } from \"./base\";\nexport * from \"./base\";\n",
            ),
            (
                "src/lib/start.ts",
                "export { createServerFn } from \"@tanstack/react-start\";\nimport { createServerFn as make } from \"@tanstack/react-start\";\nexport const factory = make;\n",
            ),
        ]);
        // No `createServerFn` in the text: the handler call alone reads it.
        let code = [
            "import { base, checked } from \"../lib/base\";",
            "import * as fns from \"../lib/again\";",
            "export const x = base.handler(async () => \"x-secret\");",
            "export const y = checked.validator((d) => d).handler(async () => \"y-secret\");",
            "export const z = fns.base.handler(async () => \"z-secret\");",
            "export const w = fns.checked.handler(async () => \"w-secret\");",
            "",
        ]
        .join("\n");
        let rel = "src/routes/fns.ts";
        let names: Vec<_> = super::find_server_fns(&code, rel, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["x", "y", "z", "w"]);
        let out = super::rewrite_client(&code, rel, &modules)
            .unwrap()
            .unwrap();
        for name in ["x", "y", "z", "w"] {
            assert!(
                out.contains(&format!(".handler({});", rpc(rel, name))),
                "{out}"
            );
        }
        assert!(
            out.contains(&format!(
                "export const y = checked.handler({});",
                rpc(rel, "y")
            )),
            "{out}"
        );
        assert!(!out.contains("-secret"), "{out}");
        assert_eq!(lines(&out), lines(&code));
        parses(&out, rel);
        let server = super::rewrite_server(&code, rel, &modules).unwrap();
        for name in ["x", "y", "z", "w"] {
            assert!(
                server.contains(&format!(
                    "export const {name}_createServerFn_handler = createServerRpc("
                )),
                "{server}"
            );
        }
        assert!(
            server.contains("fns.checked.handler(w_createServerFn_handler, "),
            "{server}"
        );

        // The factory itself through the app's module: as the module
        // re-exports it, and as a variable the module binds it to.
        let code = [
            "import { createServerFn as fn, factory } from \"../lib/start\";",
            "export const a = fn().handler(async () => \"a-secret\");",
            "export const b = factory({ method: \"GET\" }).handler(async () => \"b-secret\");",
            "",
        ]
        .join("\n");
        let names: Vec<_> = super::find_server_fns(&code, rel, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a", "b"]);

        // The builder's own module: `base` and `checked` are builders, not
        // functions; `done` is one of its own.
        let (_, base) = modules.read("src/routes/fns.ts", "../lib/base").unwrap();
        let names: Vec<_> = super::find_server_fns(&base, "src/lib/base.ts", &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["done"]);
    }

    // An import that is not a builder, a module the app does not hold, and a
    // cycle of re-exports: none is a server function, and the walk ends.
    #[test]
    fn an_import_that_is_no_builder_is_not_a_server_fn() {
        let modules = map_modules(&[
            (
                "src/other.ts",
                "export const other = { handler: (f: () => unknown) => f };\nexport const fromPkg = somePackageThing();\n",
            ),
            ("src/a.ts", "export { b as a } from \"./b\";\n"),
            ("src/b.ts", "export { a as b } from \"./a\";\nexport * from \"./a\";\n"),
        ]);
        let code = [
            "import { other, fromPkg } from \"./other\";",
            "import { missing } from \"./missing\";",
            "import { a } from \"./a\";",
            "import { handler } from \"some-package\";",
            "export const p = other.handler(async () => 1);",
            "export const q = fromPkg.handler(async () => 1);",
            "export const r = missing.handler(async () => 1);",
            "export const s = a.handler(async () => 1);",
            "export const t = handler.handler(async () => 1);",
            "",
        ]
        .join("\n");
        assert!(super::find_server_fns(&code, "src/fns.ts", &modules).is_empty());
        assert_eq!(
            super::rewrite_client(&code, "src/fns.ts", &modules),
            Ok(None)
        );
        assert_eq!(super::rewrite_server(&code, "src/fns.ts", &modules), None);
    }

    // Start's compiler reads each of the app's modules once (`moduleCache`,
    // `getModuleInfo`) and resolves a binding when a chain asks for it, its
    // kind memoized on the binding (`resolveIdentifierKind`), so following an
    // import costs it one parse per module. A chain of modules, each binding
    // two names to the next module's, must resolve in a time bounded the
    // same way: a resolution that re-reads the next module once per name
    // doubles its work at every link, and a chain this deep never ends.
    #[test]
    fn a_deep_chain_of_imported_bindings_resolves_in_bounded_time() {
        const DEPTH: usize = 28;
        let mut modules = Vec::new();
        for i in 0..DEPTH {
            let next = i + 1;
            modules.push((
                format!("src/lib/m{i}.ts"),
                format!(
                    "import {{ a as nextA, b as nextB }} from \"./m{next}\";\nexport const a = nextA;\nexport const b = nextB;\n"
                ),
            ));
        }
        modules.push((
            format!("src/lib/m{DEPTH}.ts"),
            "import { createServerFn } from \"@tanstack/react-start\";\nexport const a = createServerFn();\nexport const b = createServerFn({ method: \"GET\" });\n".to_string(),
        ));
        let code = [
            "import { a, b } from \"../lib/m0\";",
            "export const x = a.handler(async () => \"x-secret\");",
            "export const y = b.handler(async () => \"y-secret\");",
            "",
        ]
        .join("\n");
        let names: Vec<_> = returns_within(std::time::Duration::from_secs(10), move || {
            super::find_server_fns(&code, "src/routes/fns.ts", &MapModules(modules))
        })
        .into_iter()
        .map(|f| f.name)
        .collect();
        assert_eq!(names, ["x", "y"]);
    }

    // A set of modules importing from one another (a `lib/` directory whose
    // helpers use each other) is the shape an app reaches on its own. None
    // of the imports is a chain's root, so Start's compiler never resolves
    // them (`resolveImportKind` runs for a binding a chain names); a
    // resolution that follows every import at the module's load walks every
    // simple path through the set, factorially many, before it answers.
    #[test]
    fn a_set_of_mutually_importing_modules_resolves_in_bounded_time() {
        const COUNT: usize = 14;
        let mut modules = Vec::new();
        for i in 0..COUNT {
            let mut code = String::new();
            for j in (0..COUNT).filter(|j| *j != i) {
                code.push_str(&format!("import {{ h{j} }} from \"./m{j}\";\n"));
            }
            code.push_str(&format!(
                "export const h{i} = {{ handler: (f: () => unknown) => f }};\n"
            ));
            code.push_str(&format!("export const run{i} = h{i}.handler(() => 1);\n"));
            modules.push((format!("src/lib/m{i}.ts"), code));
        }
        let code = [
            "import { h0 } from \"../lib/m0\";",
            "import { createServerFn } from \"@tanstack/react-start\";",
            "export const p = h0.handler(async () => 1);",
            "export const x = createServerFn().handler(async () => \"x-secret\");",
            "",
        ]
        .join("\n");
        let names: Vec<_> = returns_within(std::time::Duration::from_secs(10), move || {
            super::find_server_fns(&code, "src/routes/fns.ts", &MapModules(modules))
        })
        .into_iter()
        .map(|f| f.name)
        .collect();
        assert_eq!(names, ["x"]);
    }

    // Whatever an app's file holds, the finder answers: the fixture app's
    // sources cut at every 32nd byte, with their imports resolving against
    // the app, are found or found to declare nothing, in bounded time.
    #[test]
    fn truncated_sources_of_the_fixture_app_are_scanned_in_bounded_time() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../e2e/fixtures/start-app");
        let mut files = Vec::new();
        let mut stack = vec![root.join("src")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("ts" | "tsx")
                ) {
                    if let Ok(code) = std::fs::read_to_string(&path) {
                        let rel = slash(path.strip_prefix(&root).unwrap());
                        files.push((rel, code));
                    }
                }
            }
        }
        assert!(!files.is_empty(), "fixture sources at {}", root.display());
        let scanned = returns_within(std::time::Duration::from_secs(60), move || {
            let modules = FsModules::new(&root);
            let mut scanned = 0;
            for (rel, code) in &files {
                for end in (0..=code.len())
                    .step_by(32)
                    .filter(|i| code.is_char_boundary(*i))
                {
                    super::find_server_fns(&code[..end], rel, &modules);
                    scanned += 1;
                }
                super::find_server_fns(code, rel, &modules);
            }
            scanned
        });
        assert!(scanned > 0);
    }

    // A builder another module exports as its default: `import base from
    // "./base"` with `export default createServerFn()`, `export default base`
    // (a variable holding one) or `export { base as default }` there, as the
    // compiler's `findExportInModule` reads `default` like any other name.
    // `export default` of a function is no builder.
    #[test]
    fn a_builder_another_module_exports_as_default_is_resolved() {
        let modules = map_modules(&[
            (
                "src/lib/direct.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport default createServerFn({ method: \"POST\" });\n",
            ),
            (
                "src/lib/named.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nconst base = createServerFn({ method: \"POST\" }).middleware([]);\nexport default base;\n",
            ),
            (
                "src/lib/listed.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nconst base = createServerFn();\nexport { base as default };\n",
            ),
            (
                "src/lib/plain.ts",
                "export default function handler(f: () => unknown) {\n  return f;\n}\n",
            ),
        ]);
        let code = [
            "import direct from \"../lib/direct\";",
            "import named from \"../lib/named\";",
            "import listed from \"../lib/listed\";",
            "import plain from \"../lib/plain\";",
            "export const a = direct.handler(async () => \"a-secret\");",
            "export const b = named.handler(async () => \"b-secret\");",
            "export const c = listed.handler(async () => \"c-secret\");",
            "export const d = plain.handler(async () => \"d-kept\");",
            "",
        ]
        .join("\n");
        let rel = "src/routes/fns.ts";
        let names: Vec<_> = super::find_server_fns(&code, rel, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a", "b", "c"]);
        let out = super::rewrite_client(&code, rel, &modules)
            .unwrap()
            .unwrap();
        for name in ["a", "b", "c"] {
            assert!(
                out.contains(&format!(".handler({});", rpc(rel, name))),
                "{out}"
            );
        }
        assert!(!out.contains("-secret"), "{out}");
        assert!(out.contains("d-kept"), "{out}");
        parses(&out, rel);
        let server = super::rewrite_server(&code, rel, &modules).unwrap();
        assert!(
            server.contains("named.handler(b_createServerFn_handler, "),
            "{server}"
        );
    }

    // A builder imported through an alias the app's resolver knows: a
    // tsconfig `paths` entry and a package.json `imports` entry, which
    // Start's compiler resolves with Vite's `this.resolve`. Both sides find
    // the function, so the client calls the id the server registers.
    #[test]
    fn a_builder_imported_through_an_alias_is_resolved_on_both_sides() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("oj-server-fns-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, code) in [
            (
                "tsconfig.json",
                "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@app/*\": [\"./src/*\"] } } }\n",
            ),
            (
                "package.json",
                "{ \"name\": \"app\", \"type\": \"module\", \"imports\": { \"#lib/*\": \"./src/lib/*\" } }\n",
            ),
            (
                "src/lib/base.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn({ method: \"POST\" });\nexport default base;\n",
            ),
            ("src/lib/kit.ts", "export { createServerFn } from \"@tanstack/react-start\";\n"),
            (
                "node_modules/pkg/index.js",
                "export const base = { handler: (f) => f };\n",
            ),
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, code).unwrap();
        }
        let modules = FsModules::new(&root);
        let from = "src/routes/fns.ts";
        let read = |specifier: &str| modules.read(from, specifier).map(|(path, _)| path);
        assert_eq!(read("@app/lib/base").as_deref(), Some("src/lib/base.ts"));
        assert_eq!(read("#lib/base").as_deref(), Some("src/lib/base.ts"));
        assert_eq!(read("#lib/base.ts").as_deref(), Some("src/lib/base.ts"));
        assert_eq!(read("@app/lib/missing"), None);
        // A package is not the app's, installed or not.
        assert_eq!(read("pkg"), None);
        assert_eq!(read("@tanstack/react-start"), None);

        let code = [
            "import { base } from \"@app/lib/base\";",
            "import viaImports from \"#lib/base\";",
            "import { createServerFn as make } from \"#lib/kit\";",
            "import * as lib from \"@app/lib/base\";",
            "import { base as pkgBase } from \"pkg\";",
            "export const a = base.handler(async () => \"a-secret\");",
            "export const b = viaImports.handler(async () => \"b-secret\");",
            "export const c = make().handler(async () => \"c-secret\");",
            "export const d = lib.base.handler(async () => \"d-secret\");",
            "export const e = pkgBase.handler(async () => \"e-kept\");",
            "",
        ]
        .join("\n");
        let names: Vec<_> = super::find_server_fns(&code, from, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a", "b", "c", "d"]);
        let out = super::rewrite_client(&code, from, &modules)
            .unwrap()
            .unwrap();
        for name in ["a", "b", "c", "d"] {
            assert!(
                out.contains(&format!(".handler({});", rpc(from, name))),
                "{out}"
            );
        }
        assert!(!out.contains("-secret"), "{out}");
        assert!(out.contains("e-kept"), "{out}");
        parses(&out, from);
        let server = super::rewrite_server(&code, from, &modules).unwrap();
        for name in ["a", "b", "c", "d"] {
            assert!(
                server.contains(&format!(
                    "export const {name}_createServerFn_handler = createServerRpc("
                )),
                "{server}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A temp app: its files written under a fresh root.
    fn temp_app(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("oj-server-fns-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, code) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, code).unwrap();
        }
        root
    }

    const ALIAS_TSCONFIG: &str = "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@app/*\": [\"./src/*\"] } } }\n";
    const ALIAS_PACKAGE: &str = "{ \"name\": \"app\", \"type\": \"module\", \"imports\": { \"#lib/*\": \"./src/lib/*\" } }\n";

    // A namespace import of the app's module names what the module exports,
    // the factory included, whether the specifier is relative or an alias:
    // the compiler's `resolveCalleeKind` resolves `kit.createServerFn` as an
    // import of `createServerFn` from the module. An aliased namespace was
    // read as a package's, whose `createServerFn` member alone is the
    // factory, and a relative one's member was never the factory.
    #[test]
    fn a_namespace_member_of_the_apps_module_is_what_it_exports() {
        let root = temp_app(
            "namespace",
            &[
                ("tsconfig.json", ALIAS_TSCONFIG),
                ("package.json", ALIAS_PACKAGE),
                (
                    "src/lib/kit.ts",
                    "import { createServerFn } from \"@tanstack/react-start\";\nexport { createServerFn };\nexport { createServerFn as make } from \"@tanstack/react-start\";\nexport const base = createServerFn({ method: \"POST\" });\nexport const createThing = () => ({ handler: (f: unknown) => f });\n",
                ),
            ],
        );
        let modules = FsModules::new(&root);
        let from = "src/routes/fns.ts";
        for specifier in ["@app/lib/kit", "#lib/kit", "../lib/kit"] {
            let code = format!(
                "import * as kit from \"{specifier}\";\nexport const a = kit.createServerFn().handler(async () => \"a-secret\");\nexport const b = kit.make({{ method: \"POST\" }}).validator((d: string) => d).handler(async () => \"b-secret\");\nexport const c = kit.base.handler(async () => \"c-secret\");\nexport const d = kit.createThing().handler(async () => \"d-kept\");\nexport const e = kit.missing().handler(async () => \"e-kept\");\n"
            );
            let names: Vec<_> = super::find_server_fns(&code, from, &modules)
                .into_iter()
                .map(|f| f.name)
                .collect();
            assert_eq!(names, ["a", "b", "c"], "{specifier}");
            let out = super::rewrite_client(&code, from, &modules)
                .unwrap()
                .unwrap();
            assert!(!out.contains("-secret"), "{specifier}: {out}");
            assert!(!out.contains(".validator("), "{specifier}: {out}");
            assert!(out.contains("d-kept") && out.contains("e-kept"), "{out}");
            parses(&out, from);
            let server = super::rewrite_server(&code, from, &modules).unwrap();
            for name in ["a", "b", "c"] {
                assert!(
                    server.contains(&format!(
                        "export const {name}_createServerFn_handler = createServerRpc("
                    )),
                    "{specifier}: {server}"
                );
            }
        }
        // A package's namespace: its `createServerFn` member alone.
        let code = "import * as start from \"@tanstack/react-start\";\nexport const a = start.createServerFn().handler(async () => 1);\nexport const b = start.make().handler(async () => 2);\n";
        let names: Vec<_> = super::find_server_fns(code, from, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    // Modules that re-export one another through an alias are each read
    // once, as through a relative specifier: forty modules in twenty layers,
    // each re-exporting both modules of the next layer, are a million paths
    // and one read of each module reached, for a name none of them exports as for one the last
    // exports. Only the modules a chain's root leads to are read: an import
    // no chain names is not followed, and a module whose chains root at the
    // factory reads none.
    #[test]
    fn modules_reached_through_an_alias_are_read_once_and_only_when_a_chain_names_them() {
        let mut files = vec![
            ("tsconfig.json".to_string(), ALIAS_TSCONFIG.to_string()),
            ("package.json".to_string(), ALIAS_PACKAGE.to_string()),
            (
                "src/lib/unused.ts".to_string(),
                "export const unused = 1;\n".to_string(),
            ),
        ];
        let depth = 20;
        for layer in 0..depth {
            for side in ["a", "b"] {
                let code = if layer + 1 < depth {
                    format!(
                        "export * from \"@app/lib/l{next}a\";\nexport * from \"#lib/l{next}b\";\n",
                        next = layer + 1
                    )
                } else if side == "b" {
                    "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn();\n".to_string()
                } else {
                    "export const plain = 1;\n".to_string()
                };
                files.push((format!("src/lib/l{layer}{side}.ts"), code));
            }
        }
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let root = temp_app("layers", &files);
        let from = "src/routes/fns.ts";
        let code = "import { base, absent } from \"@app/lib/l0a\";\nimport { unused } from \"@app/lib/unused\";\nimport { useState } from \"react\";\nexport const a = base.handler(async () => 1);\nexport const b = absent.handler(async () => unused);\n";
        let modules = FsModules::new(&root);
        let started = std::time::Instant::now();
        let names: Vec<_> = super::find_server_fns(code, from, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a"]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the scan took {:?}",
            started.elapsed()
        );
        let reads = modules.reads();
        // Every module but `l0b`, which nothing imports.
        assert_eq!(reads.len(), depth * 2 - 1, "{reads:?}");
        assert!(!reads.iter().any(|r| r.contains("unused")), "{reads:?}");
        // A file is read once for each import naming it, two for a module
        // of a layer: not once for each of the million paths to it.
        assert!(
            modules.loads() <= reads.len() * 2,
            "{} reads of {} files",
            modules.loads(),
            reads.len()
        );

        // Rooted at the factory: nothing else is read.
        let modules = FsModules::new(&root);
        let code = "import { createServerFn } from \"@tanstack/react-start\";\nimport { base } from \"@app/lib/l0a\";\nexport const a = createServerFn().handler(async () => base);\n";
        assert_eq!(super::find_server_fns(code, from, &modules).len(), 1);
        assert_eq!(modules.reads(), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    // A call that does not end in `.handler(..)` declares nothing, so its
    // root is not resolved: no module is read for it, none is listed as
    // missing, and the resolver a package or alias specifier needs is not
    // built. Resolved first, every `z.object(..)` of a server-function file
    // built one, for each file transformed.
    #[test]
    fn a_call_that_is_not_a_handler_resolves_nothing() {
        let root = temp_app(
            "not-a-handler",
            &[
                ("tsconfig.json", ALIAS_TSCONFIG),
                ("package.json", ALIAS_PACKAGE),
                ("src/lib/db.ts", "export const db = { query: () => 1 };\n"),
            ],
        );
        let code = "import { createServerFn } from \"@tanstack/react-start\";\nimport { z } from \"zod\";\nimport { db } from \"./db\";\nimport { kit } from \"@app/lib/db\";\nimport { gone } from \"./gone\";\nconst Input = z.object({ id: z.string() });\nconst rows = db.query();\nconst made = kit.make().validator(Input);\nconst lost = gone.build();\nexport const a = createServerFn().validator(Input).handler(async () => rows);\n";
        let modules = FsModules::new(&root);
        let names: Vec<_> = super::find_server_fns(code, "src/lib/fns.ts", &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a"]);
        assert_eq!(modules.reads(), Vec::<String>::new());
        assert_eq!(modules.asked(), Vec::<String>::new());
        assert_eq!(modules.unresolved(), Vec::new());
        assert_eq!(modules.loads(), 0);
        assert!(modules.resolver.get().is_none());

        // A handler on each of them does resolve its root.
        let code = format!("{code}import {{ later }} from \"@app/lib/later\";\nexport const b = db.handler(async () => 1);\nexport const c = gone.handler(async () => 1);\nexport const d = later.handler(async () => 1);\nexport const e = z.handler(async () => 1);\n");
        assert_eq!(
            super::find_server_fns(&code, "src/lib/fns.ts", &modules).len(),
            1
        );
        assert_eq!(modules.reads(), ["src/lib/db.ts"]);
        // Every relative import asked for, answered or not; of the others,
        // the ones nothing answers (a package not installed is one).
        assert_eq!(modules.asked(), ["src/lib/db", "src/lib/gone"]);
        let unresolved = |specifier: &str| ("src/lib/fns.ts".to_string(), specifier.to_string());
        assert_eq!(
            modules.unresolved(),
            [unresolved("@app/lib/later"), unresolved("zod")]
        );
        assert_eq!(modules.resolve("src/lib/fns.ts", "@app/lib/later"), None);
        std::fs::write(root.join("src/lib/later.ts"), "export const later = 1;\n").unwrap();
        assert_eq!(
            FsModules::new(&root)
                .resolve("src/lib/fns.ts", "@app/lib/later")
                .as_deref(),
            Some("src/lib/later.ts")
        );
        assert_eq!(super::resolve_relative(&root, "src/lib/gone"), None);
        std::fs::write(root.join("src/lib/gone.tsx"), "export const gone = 1;\n").unwrap();
        assert_eq!(
            super::resolve_relative(&root, "src/lib/gone").as_deref(),
            Some("src/lib/gone.tsx")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // Modules that each re-export all of the others: a name none exports,
    // and one the last declares, are answered looking at each module once
    // in a search, as the compiler's `visitedModules` does. Asked again on
    // every path to it, twelve such modules were forty million paths, ten
    // times more with each one added. The same for layers whose last
    // re-exports the first.
    #[test]
    fn modules_re_exporting_one_another_are_each_looked_at_once() {
        let builder = "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn();\n";
        let count = 24;
        let mut files = Vec::new();
        for i in 0..count {
            let mut code: String = (0..count)
                .filter(|j| *j != i)
                .map(|j| format!("export * from \"./c{j}\";\n"))
                .collect();
            if i + 1 == count {
                code.push_str("export * from \"./builder\";\n");
            }
            files.push((format!("src/lib/c{i}.ts"), code));
        }
        let depth = 24;
        for layer in 0..depth {
            for side in ["a", "b"] {
                let next = (layer + 1) % depth;
                let mut code =
                    format!("export * from \"./l{next}a\";\nexport * from \"./l{next}b\";\n");
                if layer + 1 == depth && side == "b" {
                    code.push_str("export * from \"./builder\";\n");
                }
                files.push((format!("src/lib/l{layer}{side}.ts"), code));
            }
        }
        files.push(("src/lib/builder.ts".to_string(), builder.to_string()));
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let root = temp_app("star-clique", &files);
        let started = std::time::Instant::now();
        for (first, second) in [("c0", "c7"), ("c7", "c0"), ("l0a", "l9b"), ("l9b", "l0a")] {
            let code = format!("import {{ absent, base as one }} from \"./{first}\";\nimport {{ base as two, absent as gone }} from \"./{second}\";\nexport const a = absent.handler(async () => 1);\nexport const b = one.handler(async () => 2);\nexport const c = two.handler(async () => 3);\nexport const d = gone.handler(async () => 4);\n");
            let modules = FsModules::new(&root);
            let names: Vec<_> = super::find_server_fns(&code, "src/lib/fns.ts", &modules)
                .into_iter()
                .map(|f| f.name)
                .collect();
            assert_eq!(names, ["b", "c"], "{first} first");
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the scans took {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // Two `export *` of a name: the first module exporting it is the one
    // asked, as the compiler's `findExportInModule` returns the first
    // binding found. A builder behind a name the earlier module exports as
    // something else is not looked for.
    #[test]
    fn the_first_export_star_that_exports_a_name_answers_for_it() {
        let builder = "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn();\n";
        let root = temp_app(
            "star-order",
            &[
                ("src/lib/plain.ts", "export const base = 1;\n"),
                ("src/lib/via.ts", "export * from \"./plain\";\n"),
                ("src/lib/builder.ts", builder),
                ("src/lib/other.ts", "export const other = 1;\n"),
                (
                    "src/lib/plain-first.ts",
                    "export * from \"./via\";\nexport * from \"./builder\";\n",
                ),
                (
                    "src/lib/builder-first.ts",
                    "export * from \"./other\";\nexport * from \"./builder\";\nexport * from \"./via\";\n",
                ),
            ],
        );
        let code = "import { base as one } from \"./plain-first\";\nimport { base as two } from \"./builder-first\";\nexport const a = one.handler(async () => 1);\nexport const b = two.handler(async () => 2);\n";
        let modules = FsModules::new(&root);
        let names: Vec<_> = super::find_server_fns(code, "src/lib/fns.ts", &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["b"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    // `m` re-exports all of `n` and of `o`, and `n` all of `m`: both export
    // what `o` declares, whichever is asked first, each search starting with
    // no module looked at (the compiler's `visitedModules` is one search's).
    // Asking `m` asks `n`, which ends at `m`; kept as `n`'s own answer, that
    // left the second of two imports with nothing, in the order written.
    #[test]
    fn a_builder_behind_a_cycle_of_export_stars_is_found_from_every_module_of_it() {
        let files = [
            ("src/lib/m.ts", "export * from \"./n\";\nexport * from \"./o\";\n"),
            ("src/lib/n.ts", "export * from \"./m\";\n"),
            (
                "src/lib/o.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn();\n",
            ),
            ("src/lib/via.ts", "import { base } from \"./n\";\nexport const built = base.validator(() => 1);\n"),
        ];
        let root = temp_app("star-cycle", &files);
        for (first, second) in [("./m", "./n"), ("./n", "./m")] {
            let code = format!("import {{ base as one, absent }} from \"{first}\";\nimport {{ base as two }} from \"{second}\";\nimport {{ built }} from \"./via\";\nexport const a = one.handler(async () => 1);\nexport const b = two.handler(async () => 2);\nexport const c = built.handler(async () => 3);\nexport const d = absent.handler(async () => 4);\n");
            let modules = FsModules::new(&root);
            let names: Vec<_> = super::find_server_fns(&code, "src/lib/fns.ts", &modules)
                .into_iter()
                .map(|f| f.name)
                .collect();
            assert_eq!(names, ["a", "b", "c"], "{first} first");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // Two modules that import one another: a builder of one, built on the
    // other's, is resolved binding by binding (the compiler's `visited` holds
    // a module's name, not the module), through an alias as through a
    // relative specifier.
    #[test]
    fn a_builder_through_a_cycle_of_aliased_modules_is_resolved() {
        let root = temp_app(
            "cycle",
            &[
                ("tsconfig.json", ALIAS_TSCONFIG),
                ("package.json", ALIAS_PACKAGE),
                (
                    "src/lib/authed.ts",
                    "import { root } from \"@app/lib/fns\";\nexport const authed = root.middleware([]);\nexport default authed;\n",
                ),
            ],
        );
        let from = "src/lib/fns.ts";
        let code = "import { createServerFn } from \"@tanstack/react-start\";\nimport { authed } from \"@app/lib/authed\";\nimport viaDefault from \"#lib/authed\";\nexport const root = createServerFn({ method: \"POST\" });\nexport const a = authed.handler(async () => \"a-secret\");\nexport const b = viaDefault.handler(async () => \"b-secret\");\n";
        std::fs::write(root.join(from), code).unwrap();
        let modules = FsModules::new(&root);
        let names: Vec<_> = super::find_server_fns(code, from, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a", "b"]);
        // A cycle with no factory in it ends, a builder to no one.
        let looped = temp_app(
            "cycle-empty",
            &[
                ("tsconfig.json", ALIAS_TSCONFIG),
                (
                    "src/lib/one.ts",
                    "export { default } from \"@app/lib/two\";\nexport * from \"@app/lib/two\";\n",
                ),
                (
                    "src/lib/two.ts",
                    "export { default } from \"@app/lib/one\";\nexport * from \"@app/lib/one\";\n",
                ),
            ],
        );
        let modules = FsModules::new(&looped);
        let code = "import one, { base } from \"@app/lib/one\";\nexport const a = one.handler(async () => 1);\nexport const b = base.handler(async () => 2);\n";
        assert_eq!(
            super::find_server_fns(code, "src/routes/fns.ts", &modules),
            vec![]
        );
        for dir in [root, looped] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // A module's own export wins over an `export *` written before it, as
    // the compiler's `findExportInModule` reads the module's export map
    // first: a default that is a function is no builder though a starred
    // module's default is one; `export *` is still followed for a name the
    // module does not export itself.
    #[test]
    fn a_modules_own_default_export_wins_over_an_export_star() {
        let modules = map_modules(&[
            (
                "src/lib/builder.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport default createServerFn();\nexport const named = createServerFn();\n",
            ),
            (
                "src/lib/own.ts",
                "export * from \"./builder\";\nexport default function plain() {}\n",
            ),
            ("src/lib/starred.ts", "export * from \"./builder\";\n"),
        ]);
        let code = "import own, { named } from \"../lib/own\";\nimport starred from \"../lib/starred\";\nexport const a = own.handler(async () => 1);\nexport const b = named.handler(async () => 2);\nexport const c = starred.handler(async () => 3);\n";
        let names: Vec<_> = super::find_server_fns(code, "src/routes/fns.ts", &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["b", "c"]);
    }

    // The root given through a symlink: the resolver answers with the real
    // path, which is still the app's module. A file outside the root, which
    // an alias may name, is not.
    #[cfg(unix)]
    #[test]
    fn an_alias_resolves_under_a_symlinked_root_and_not_outside_it() {
        let real = temp_app(
            "symlink-real",
            &[
                (
                    "app/tsconfig.json",
                    "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@app/*\": [\"./src/*\"], \"@out/*\": [\"../outside/*\"] } } }\n",
                ),
                ("app/package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                (
                    "app/src/lib/base.ts",
                    "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn();\n",
                ),
                (
                    "outside/base.ts",
                    "import { createServerFn } from \"@tanstack/react-start\";\nexport const base = createServerFn();\n",
                ),
            ],
        );
        let link =
            real.with_file_name(format!("oj-server-fns-symlink-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(real.join("app"), &link).unwrap();
        let modules = FsModules::new(&link);
        let from = "src/routes/fns.ts";
        let read = |specifier: &str| modules.read(from, specifier).map(|(path, _)| path);
        assert_eq!(read("@app/lib/base").as_deref(), Some("src/lib/base.ts"));
        assert_eq!(read("@out/base"), None);
        let code = "import { base } from \"@app/lib/base\";\nimport { base as out } from \"@out/base\";\nexport const a = base.handler(async () => 1);\nexport const b = out.handler(async () => 2);\n";
        let names: Vec<_> = super::find_server_fns(code, from, &modules)
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a"]);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&real);
    }

    // `FsModules` resolves a relative specifier as Vite's `tryCleanFsResolve`
    // does: the file as written, a JS import's TypeScript source, the default
    // extensions in order, a directory's index; a package is not the app's.
    #[test]
    fn fs_modules_resolve_a_relative_import_as_vite_does() {
        let root = std::env::temp_dir().join(format!("oj-server-fns-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, code) in [
            ("src/lib/base.functions.ts", "export const base = 1;\n"),
            ("src/lib/plain.mjs", "export const plain = 1;\n"),
            ("src/lib/plain.ts", "export const shadowed = 1;\n"),
            ("src/lib/typed.ts", "export const typed = 1;\n"),
            ("src/lib/wide.tsx", "export const wide = 1;\n"),
            ("src/lib/dir/index.ts", "export const dir = 1;\n"),
            ("src/lib/withExt.js", "export const js = 1;\n"),
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, code).unwrap();
        }
        let modules = FsModules::new(&root);
        let from = "src/routes/index.tsx";
        let read = |specifier: &str| modules.read(from, specifier).map(|(path, _)| path);
        assert_eq!(
            read("../lib/base.functions").as_deref(),
            Some("src/lib/base.functions.ts")
        );
        assert_eq!(
            read("../lib/withExt.js").as_deref(),
            Some("src/lib/withExt.js")
        );
        assert_eq!(read("../lib/typed.js").as_deref(), Some("src/lib/typed.ts"));
        assert_eq!(read("../lib/wide.js").as_deref(), Some("src/lib/wide.tsx"));
        // `.mjs` comes before `.ts` in Vite's extension order.
        assert_eq!(read("../lib/plain").as_deref(), Some("src/lib/plain.mjs"));
        assert_eq!(read("../lib/dir").as_deref(), Some("src/lib/dir/index.ts"));
        assert_eq!(
            read("./../lib/./dir/index").as_deref(),
            Some("src/lib/dir/index.ts")
        );
        assert_eq!(read("../lib/missing"), None);
        assert_eq!(read("@tanstack/react-start"), None);
        assert_eq!(read("some-package/base"), None);
        let (path, code) = modules.read(from, "../lib/base.functions").unwrap();
        assert_eq!(
            (path.as_str(), code.as_str()),
            ("src/lib/base.functions.ts", "export const base = 1;\n")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    const TWO_FACTORIES: &str =
        "import { createServerFn, createMiddleware } from \"@tanstack/react-start\";\n";

    // Start's compiler walks a module whole when it names another of the
    // lookup kinds the environment compiles (`areAllKindsTopLevelOnly` is
    // false), so a declarator inside a function is a server function, and
    // a rooted chain that initializes no variable throws `createServerFn
    // must be assigned to a variable!`. A module naming `createServerFn`
    // alone is read by its top-level declarations, where neither is seen.
    // `createMiddleware` is a lookup kind of the client alone
    // (`LookupKindsPerEnv`): the ssr caller and the provider of a module
    // naming it and the factory read the top-level declarations (verified
    // against the installed compiler on all four forms, with and without
    // `createMiddleware`, in each environment).
    #[test]
    fn a_nested_declarator_compiles_when_another_factory_is_named() {
        let nested = "export function make() { const x = createServerFn().handler(() => \"secret\"); return x }\n";
        let code = format!("{TWO_FACTORIES}{nested}");
        let out = client(&code, "src/n.ts");
        assert!(
            out.contains(&format!("handler({})", rpc("src/n.ts", "x"))),
            "{out}"
        );
        assert!(!out.contains("\"secret\""), "{out}");
        parses(&out, "src/n.ts");
        let fns = find_server_fns(&code, "src/n.ts");
        assert_eq!(fns.len(), 1);
        assert_eq!(fns[0].name, "x");
        assert_eq!(
            &code[fns[0].decl_start..fns[0].decl_start + 7],
            "const x",
            "the declaration starts at its own statement"
        );
        // The provider and the ssr caller read the module's top level: the
        // middleware factory is not one of the server's lookup kinds.
        assert_eq!(super::rewrite_ssr_caller(&code, "src/n.ts", &()), Ok(None));
        assert_eq!(
            super::rewrite_server_provider(&code, "src/n.ts", &()),
            Ok(None)
        );
        assert_eq!(rewrite_server(&code, "src/n.ts"), None);
        assert!(super::find_server_fns_for(&code, "src/n.ts", &(), Env::Server).is_empty());
        // An environment-only factory is a lookup kind of both sides: the
        // server walks the module whole and sees it too.
        let both = format!("import {{ createServerFn, createIsomorphicFn }} from \"@tanstack/react-start\";\n{nested}");
        let ssr = super::rewrite_ssr_caller(&both, "src/n.ts", &())
            .unwrap()
            .unwrap();
        assert!(ssr.contains("createSsrRpc("), "{ssr}");
        // The provider exports the sibling (its dead-code pass then drops
        // the function nothing reads once its export is made local, as the
        // compiler's does).
        let provider = super::rewrite_server_provider(&both, "src/n.ts", &())
            .unwrap()
            .unwrap();
        assert!(
            provider.contains("export { x_createServerFn_handler };"),
            "{provider}"
        );
        assert_eq!(
            super::find_server_fns_for(&both, "src/n.ts", &(), Env::Server).len(),
            1
        );

        for loose in [
            "export const api = { get: createServerFn().handler(() => 1) };\n",
            "export default createServerFn().handler(() => 1);\n",
            "export function make() { return createServerFn().handler(() => 1); }\n",
        ] {
            let code = format!("{TWO_FACTORIES}{loose}");
            let err = rewrite_client(&code, "src/l.ts").unwrap_err();
            assert!(
                err.0.contains("must be assigned to a variable"),
                "{loose}: {err}"
            );
            // The server's fast scan sees no chain to reject.
            assert_eq!(
                super::rewrite_server_provider(&code, "src/l.ts", &()),
                Ok(None),
                "{loose}"
            );
            assert_eq!(
                super::rewrite_ssr_caller(&code, "src/l.ts", &()),
                Ok(None),
                "{loose}"
            );
            let code = format!("import {{ createServerFn, createServerOnlyFn }} from \"@tanstack/react-start\";\n{loose}");
            for err in [
                rewrite_client(&code, "src/l.ts").unwrap_err(),
                super::rewrite_server_provider(&code, "src/l.ts", &()).unwrap_err(),
                super::rewrite_ssr_caller(&code, "src/l.ts", &()).unwrap_err(),
            ] {
                assert!(
                    err.0.contains("must be assigned to a variable"),
                    "{loose}: {err}"
                );
            }
            // The scan has no error channel: a module the rewrite rejects
            // declares nothing to it.
            assert!(find_server_fns(&code, "src/l.ts").is_empty(), "{loose}");
        }
        // A chain that is a longer chain's inner call is no candidate, in a
        // declarator or not (the compiler's `chainCallPaths`).
        let inner = format!(
            "{TWO_FACTORIES}export const x = createServerFn().handler(() => 1).extra();\nexport const api = {{ get: createServerFn().handler(() => 1).extra() }};\n"
        );
        assert_eq!(rewrite_client(&inner, "src/i.ts"), Ok(None));

        // The factory alone: the fast scan over the top-level declarations.
        for shape in [
            nested,
            "export const api = { get: createServerFn().handler(() => 1) };\n",
            "export default createServerFn().handler(() => 1);\n",
            "export function make() { return createServerFn().handler(() => 1); }\n",
        ] {
            let code = format!("{IMPORT}{shape}");
            assert_eq!(rewrite_client(&code, "src/f.ts"), Ok(None), "{shape}");
            assert!(find_server_fns(&code, "src/f.ts").is_empty(), "{shape}");
        }
    }

    // `createServerFn must be assigned to a simple identifier, not a
    // destructuring pattern`, thrown for a candidate found either way.
    #[test]
    fn a_destructured_declarator_is_an_error() {
        for prefix in [IMPORT, TWO_FACTORIES] {
            let code =
                format!("{prefix}export const {{ a }} = createServerFn().handler(() => 1);\n");
            let err = rewrite_client(&code, "src/d.ts").unwrap_err();
            assert!(err.0.contains("not a destructuring pattern"), "{err}");
        }
        // One that is not rooted is nothing.
        let code = format!("{IMPORT}export const {{ a }} = other().handler(() => 1);\n");
        assert_eq!(rewrite_client(&code, "src/d.ts"), Ok(None));
    }

    // `handler() must be called with an expression, not a SpreadElement`:
    // a spread handler argument is neither replaced on the callers nor
    // extracted by the provider.
    #[test]
    fn a_spread_handler_argument_is_an_error() {
        let code = format!("{IMPORT}export const x = createServerFn().handler(...args);\n");
        for err in [
            rewrite_client(&code, "src/s.ts").unwrap_err(),
            super::rewrite_server_provider(&code, "src/s.ts", &()).unwrap_err(),
            super::rewrite_ssr_caller(&code, "src/s.ts", &()).unwrap_err(),
        ] {
            assert!(err.0.contains("SpreadElement"), "{err}");
        }
        assert!(find_server_fns(&code, "src/s.ts").is_empty());
    }

    // `handleCreateServerFn` keeps a `functionNameSet` per module: a second
    // declarator of the same name takes `<name>_createServerFn_handler_1`
    // (`incrementFunctionNameVersion`), and its id hashes that name
    // (`src/test.ts--a_createServerFn_handler_1`).
    #[test]
    fn a_name_declared_twice_gets_versioned_handlers() {
        let code = format!(
            "{IMPORT}var a = createServerFn().handler(async () => 1);\nvar a = createServerFn().handler(async () => 2);\n"
        );
        let fns = find_server_fns(&code, "src/test.ts");
        let handlers: Vec<&str> = fns.iter().map(|f| f.handler.as_str()).collect();
        assert_eq!(
            handlers,
            ["a_createServerFn_handler", "a_createServerFn_handler_1"]
        );
        let first = handler_id("src/test.ts", "a_createServerFn_handler");
        let second = handler_id("src/test.ts", "a_createServerFn_handler_1");
        assert_eq!(first, server_fn_id("src/test.ts", "a"));
        assert_ne!(first, second);
        let out = client(&code, "src/test.ts");
        assert!(
            out.contains(&format!("createClientRpc({first:?})")),
            "{out}"
        );
        assert!(
            out.contains(&format!("createClientRpc({second:?})")),
            "{out}"
        );
        let provider = super::rewrite_server_provider(&code, "src/test.ts", &())
            .unwrap()
            .unwrap();
        assert!(
            provider.contains("export { a_createServerFn_handler, a_createServerFn_handler_1 };"),
            "{provider}"
        );
        assert!(
            provider.contains(&format!(
                "const a_createServerFn_handler_1 = createServerRpc({{ id: {second:?}, name: \"a\""
            )),
            "{provider}"
        );
        parses(&provider, "src/test.ts");
        assert_eq!(
            increment_name_version("a_createServerFn_handler_1"),
            "a_createServerFn_handler_2"
        );
        assert_eq!(
            increment_name_version("a_1_createServerFn_handler"),
            "a_1_createServerFn_handler_1"
        );
    }

    // The compiler's `resolveKnownImportKind` knows TanStack's packages
    // alone; a package it cannot load throws `could not load module info`,
    // so a `createServerFn` from `some-lib` is no factory (an earlier oj
    // took any package's `createServerFn` as it).
    #[test]
    fn the_factory_from_a_package_that_is_not_tanstacks_is_none() {
        let root = temp_app("some-lib", &[("package.json", "{ \"name\": \"app\" }\n")]);
        let modules = FsModules::new(&root);
        let code = "import { createServerFn } from \"some-lib\";\nexport const f = createServerFn().handler(() => 1);\n";
        assert!(super::find_server_fns(code, "src/f.ts", &modules).is_empty());
        assert_eq!(super::rewrite_client(code, "src/f.ts", &modules), Ok(None));
        assert_eq!(super::rewrite_server(code, "src/f.ts", &modules), None);
        // TanStack's own packages, under any name, still are.
        let known = "import { createServerFn } from \"@tanstack/solid-start\";\nexport const f = createServerFn().handler(() => 1);\n";
        assert_eq!(super::find_server_fns(known, "src/f.ts", &modules).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    // A provider module the parser cannot read is left as it is (`Ok(None)`):
    // Start's compiler throws its parse error instead. oj's choice: the
    // module fails to parse in the bundler too, which reports the error
    // where it is, and the client rewrite of the same module fails loudly
    // when it names the factory.
    #[test]
    fn a_provider_that_does_not_parse_is_left_alone() {
        let code = format!("{IMPORT}export const x = createServerFn().handler(\n");
        assert_eq!(
            super::rewrite_server_provider(&code, "src/p.ts", &()),
            Ok(None)
        );
        assert!(rewrite_client(&code, "src/p.ts").is_err());
    }

    // Names resolve at module level, without scopes: the compiler's
    // `resolveExprKind` reads the module's bindings (`extractModuleInfo`),
    // so a parameter shadowing the factory inside a function does not hide
    // a nested chain from it.
    #[test]
    fn a_name_is_resolved_at_module_level_without_scope() {
        let code = format!(
            "{TWO_FACTORIES}export function make(createServerFn: any) {{ const x = createServerFn().handler(() => \"secret\"); return x }}\n"
        );
        let out = client(&code, "src/sh.ts");
        assert!(
            out.contains(&format!("handler({})", rpc("src/sh.ts", "x"))),
            "{out}"
        );
        assert!(!out.contains("\"secret\""), "{out}");
    }

    // The reviewer's g.ts against the installed compiler: with
    // `createMiddleware` named, the client walks the module whole and
    // compiles the nested `inner`; the ssr caller and the provider read the
    // top level, the provider exporting the two top-level handlers alone.
    #[test]
    fn the_whole_walk_is_the_environments() {
        let code = "import { createServerFn, createMiddleware } from '@tanstack/react-start'\nvar fn = createServerFn().handler(() => 1)\nvar fn = createServerFn().handler(() => 2)\nexport { fn }\nexport function make() { const inner = createServerFn().handler(() => 1); return inner }\n";
        let out = client(code, "src/g.ts");
        assert!(
            out.contains(&format!("handler({})", rpc("src/g.ts", "inner"))),
            "{out}"
        );
        let names = |env: Env| -> Vec<String> {
            super::find_server_fns_for(code, "src/g.ts", &(), env)
                .into_iter()
                .map(|f| f.handler)
                .collect()
        };
        assert_eq!(
            names(Env::Client),
            [
                "fn_createServerFn_handler",
                "fn_createServerFn_handler_1",
                "inner_createServerFn_handler"
            ]
        );
        assert_eq!(
            names(Env::Server),
            ["fn_createServerFn_handler", "fn_createServerFn_handler_1"]
        );
        let ssr = ssr(code, "src/g.ts");
        assert!(
            ssr.contains("const inner = createServerFn().handler(() => 1)"),
            "{ssr}"
        );
        let provider = provider(code, "src/g.ts");
        assert!(
            provider.contains("export { fn_createServerFn_handler, fn_createServerFn_handler_1 };"),
            "{provider}"
        );
        assert!(
            !provider.contains("inner_createServerFn_handler"),
            "{provider}"
        );
        let dev = rewrite_server(code, "src/g.ts").unwrap();
        assert!(!dev.contains("inner_createServerFn_handler"), "{dev}");

        // l.ts: an `export default` chain is the client's error alone.
        let code = "import { createServerFn, createMiddleware } from '@tanstack/react-start'\nexport default createServerFn().handler(() => 1)\n";
        let err = rewrite_client(code, "src/l.ts").unwrap_err();
        assert!(err.0.contains("must be assigned to a variable!"), "{err}");
        assert_eq!(super::rewrite_ssr_caller(code, "src/l.ts", &()), Ok(None));
        assert_eq!(
            super::rewrite_server_provider(code, "src/l.ts", &()),
            Ok(None)
        );

        // m.tsx: the `ClientOnlyJSX` kind is the server's alone, and its
        // text pattern (`<ClientOnly`, or an import list naming
        // `ClientOnly`) sends the server through the whole walk, where the
        // object property is the error; the client reads the top level and
        // leaves the module.
        let code = "import { ClientOnly } from '@tanstack/react-router'\nimport { createServerFn } from '@tanstack/react-start'\nexport function make() { const inner = createServerFn().handler(() => 1); return inner }\nexport const obj = { fn: createServerFn().handler(() => 2) }\n";
        assert_eq!(rewrite_client(code, "src/m.tsx"), Ok(None));
        for err in [
            super::rewrite_ssr_caller(code, "src/m.tsx", &()).unwrap_err(),
            super::rewrite_server_provider(code, "src/m.tsx", &()).unwrap_err(),
        ] {
            assert!(err.0.contains("must be assigned to a variable!"), "{err}");
        }
        assert!(super::walks_whole(
            "<ClientOnly fallback={null}>",
            Env::Server
        ));
        assert!(super::walks_whole(
            "import {\n  Link,\n  ClientOnly as CO,\n} from 'x'",
            Env::Server
        ));
        assert!(!super::walks_whole(
            "import { ClientOnlyThing } from 'x'",
            Env::Server
        ));
        assert!(!super::walks_whole("<ClientOnly />", Env::Client));
        assert!(super::walks_whole("createMiddleware", Env::Client));
        assert!(!super::walks_whole("createMiddleware", Env::Server));
        assert!(super::walks_whole("createClientOnlyFn", Env::Server));
    }

    // A directive without its `;` (`'use client'` then a newline): the
    // import lands on the directive's line as the others do, but a `;`
    // keeps the directive a statement of its own, as the compiler does
    // when it unshifts the import into the body.
    #[test]
    fn the_import_after_an_unterminated_directive_is_a_statement_of_its_own() {
        let code = format!(
            "'use client'\n{IMPORT}export const d = createServerFn().validator((x: number) => x).handler(async () => 1);\n"
        );
        let out = client(&code, "src/d.ts");
        assert!(
            out.starts_with(&format!("'use client'; {CLIENT_IMPORT}\n")),
            "{out}"
        );
        parses(&out, "src/d.ts");
        assert_eq!(lines(&out), lines(&code));
        let out = ssr(&code, "src/d.ts");
        assert!(
            out.starts_with(
                "'use client'; import { createSsrRpc } from \"@tanstack/react-start/ssr-rpc\"; \n"
            ),
            "{out}"
        );
        parses(&out, "src/d.ts");
        assert_eq!(lines(&out), lines(&code));
        let out = provider(&code, "src/d.ts");
        assert!(
            out.starts_with(
                "'use client'; import { createServerRpc } from \"@tanstack/react-start/server-rpc\"; \n"
            ),
            "{out}"
        );
        parses(&out, "src/d.ts");
        // The provider's export list is appended on lines of its own.
        assert_eq!(lines(&out), lines(&code) + 2);
        // The dev host's rewrite keeps the prologue first too, instead of
        // writing its import ahead of the directive.
        let out = rewrite_server(&code, "src/d.ts").unwrap();
        assert!(
            out.starts_with(
                "'use client'; import { createServerRpc } from \"@tanstack/react-start/server-rpc\"; \n"
            ),
            "{out}"
        );
        parses(&out, "src/d.ts");
        assert_eq!(lines(&out), lines(&code));
        let terminated = format!(
            "\"use client\";\n{IMPORT}export const d = createServerFn().handler(async () => 1);\n"
        );
        let out = rewrite_server(&terminated, "src/d.ts").unwrap();
        assert!(
            out.starts_with(
                "\"use client\"; import { createServerRpc } from \"@tanstack/react-start/server-rpc\"; \n"
            ),
            "{out}"
        );
        let hashbang = format!(
            "#!/usr/bin/env node\n{IMPORT}export const h = createServerFn().handler(async () => 1);\n"
        );
        let out = rewrite_server(&hashbang, "src/h.ts").unwrap();
        assert!(
            out.starts_with(
                "#!/usr/bin/env node\nimport { createServerRpc } from \"@tanstack/react-start/server-rpc\"; "
            ),
            "{out}"
        );
    }

    // `createServerFn().validator() must be called with a validator!`, on
    // every side (handleCreateServerFn checks the validator links before
    // the handler).
    #[test]
    fn a_validator_without_an_argument_is_an_error() {
        for link in ["validator", "inputValidator"] {
            let code = format!(
                "{IMPORT}export const v = createServerFn().{link}().handler(async () => 1);\n"
            );
            for err in [
                rewrite_client(&code, "src/v.ts").unwrap_err(),
                super::rewrite_ssr_caller(&code, "src/v.ts", &()).unwrap_err(),
                super::rewrite_server_provider(&code, "src/v.ts", &()).unwrap_err(),
            ] {
                assert!(
                    err.0.contains(&format!(
                        "createServerFn().{link}() must be called with a validator!"
                    )),
                    "{err}"
                );
            }
            assert!(find_server_fns(&code, "src/v.ts").is_empty());
            assert_eq!(rewrite_server(&code, "src/v.ts"), None);
        }
        // One with an argument is stripped for the client as before.
        let code = format!(
            "{IMPORT}export const v = createServerFn().validator(Number).handler(async () => 1);\n"
        );
        let out = client(&code, "src/v.ts");
        assert!(!out.contains("validator"), "{out}");
    }
}
