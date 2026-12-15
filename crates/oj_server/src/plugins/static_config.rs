// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Reads a literal vite.config in Rust, so a dev boot whose config is only
//! oj's native plugins plus plain values starts no JS engine at all.
//!
//! The accepted shape is narrow on purpose: imports of `vite`'s
//! `defineConfig`, `@vitejs/plugin-react`, `@stylexjs/unplugin`,
//! `lovable-tagger`'s `componentTagger`, `@tanstack/react-start/plugin/vite`'s
//! `tanstackStart`, `@tailwindcss/vite`, `vite-tsconfig-paths` and `path`, then `export default`
//! of an object, of `defineConfig({...})`, or of a function of the config
//! env (`({ mode, command }) => ({...})`, as `defineConfig`'s argument or
//! bare) returning such an object, holding `plugins: [react(),
//! stylex.vite({...}), componentTagger()]` (an entry may be guarded by
//! `mode === "…" &&` or `command === "…" &&`, and the list may end in
//! `.filter(Boolean)`), `server.port`, `server.host`, `server.hmr.overlay`,
//! `resolve.alias`, `resolve.dedupe` and the inert `logLevel` /
//! `clearScreen`. Anything else (another statement, a spread, an env read,
//! a plugin with options) returns None and the config is evaluated on an
//! engine as before.
//!
//! The output is what `vite-extract.mjs` emits for that config under the
//! Vite and plugin-react versions below (`vite8-react-serve.json`), with the
//! root-dependent and config-dependent fields filled in;
//! `crates/oj/tests/static_config_parity.rs` holds the two equal, under
//! each of those versions. A config that lists `tanstackStart()` is a
//! TanStack Start app's: it is read here and filled from the Start template
//! by static_start_config ([`static_start_config::read_plain`]).

use std::path::{Component, Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, ArrowFunctionExpression, BinaryOperator, BindingPattern,
    Expression, ImportDeclarationSpecifier, LogicalOperator, ModuleExportName, ObjectExpression,
    ObjectPropertyKind, PropertyKey, PropertyKind, Statement,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde_json::{Map, Value};

use super::static_start_config::StartOptions;

const TEMPLATE: &str = include_str!("../assets/vite8-react-serve.json");

/// The installs the template was taken from, and the parity test runs
/// against on the fixtures that pin them: vite 8.3.5 with plugin-react 6.1.2
/// (e2e/fixtures/stylex-app), vite 8.3.8 with plugin-react 6.0.5
/// (e2e/fixtures/react-app); the extractor's output is the same on both.
/// The two pairs across are accepted on that evidence: plugin-react's config
/// hooks read the command alone, so its contribution does not move with
/// Vite's version. Defaults move between minors (8.0's `fs.deny`, its
/// `build.rolldownOptions.platform`) and can between patches, so a version
/// not listed goes to the engine; one the parity test proves equal is added
/// here.
const VITE: &[&str] = &["8.3.5", "8.3.8"];
const PLUGIN_REACT: &[&str] = &["6.0.5", "6.1.2"];
const STYLEX_UNPLUGIN: &[&str] = &["0.19.2"];
/// `lovable-tagger` versions whose plugin is `lovable-plugin`, `enforce: "pre"`,
/// with no `config` hook and a `configResolved` that only reads, so listing it
/// changes nothing the extractor reads (checked on each version's dist). The
/// engine imports the package whenever the config does, so an import with no
/// install, or another version, goes to the engine.
const LOVABLE_TAGGER: &[&str] = &[
    "1.3.0", "1.3.1", "1.3.2", "1.3.3", "1.3.4", "1.3.5", "1.3.6", "1.3.7",
];

/// The extraction output for `vite` (the app's vite.config), or None when the
/// config is not one this reader accepts or the installed toolchain is not
/// the one its template was taken from. `DEBUG=oj:boot` prints why it
/// declined, once per reason.
pub(crate) fn static_extraction(
    root: &Path,
    vite: &Path,
    command: &str,
    mode: &str,
) -> Option<Value> {
    match read_any(root, vite, command, mode) {
        Ok(out) => Some(out),
        Err(reason) => {
            static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
            if !said.contains(&reason) {
                crate::boot_phase(&format!("vite-extract static declined: {reason}"));
                said.push(reason);
            }
            None
        }
    }
}

/// The reader for `vite`: the config package's when the config imports
/// it (static_start_config), else the literal one here.
pub(crate) fn read_any(
    root: &Path,
    vite: &Path,
    command: &str,
    mode: &str,
) -> Result<Value, String> {
    let source =
        std::fs::read_to_string(vite).map_err(|e| format!("{} unreadable: {e}", vite.display()))?;
    if super::static_start_config::applies_to(&source) {
        super::static_start_config::read_source(root, vite, &source, command, mode)
    } else {
        read_source(root, vite, &source, command, mode)
    }
}

/// The package.json nearest `file` that is there at all, parsed: what
/// rolldown's resolver and Node's module loader go by (both stop at the
/// first one, valid or not, and pass over one they cannot read, as over a
/// directory of that name). `Err` holds the path of one that is not JSON to
/// both: bytes that are not UTF-8 included, which they refuse where
/// `JSON.parse` on Node's lenient decoding does not. A leading BOM is read
/// past by both.
fn nearest_manifest(file: &Path) -> Result<Option<(PathBuf, Value)>, PathBuf> {
    for dir in file.ancestors().skip(1) {
        let path = dir.join("package.json");
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let parsed = std::str::from_utf8(&bytes).ok().and_then(|text| {
            serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(text)).ok()
        });
        return match parsed {
            Some(data) => Ok(Some((path, data))),
            None => Err(path),
        };
    }
    Ok(None)
}

/// Why Vite's own load of this config fails on the package.json files
/// around it, when it does. Evaluation then reports it as Vite does; the
/// reader would start a server Vite refuses.
///
/// - Vite bundles the config with rolldown, whose resolver reads the
///   package.json nearest the config (by the path it was given, not a
///   symlink's target) and fails the build on one that is not JSON.
/// - A config Vite takes for CommonJS (`.cjs`/`.cts`, or neither `.mjs` nor
///   `.mts` under a nearest loadable package.json without `"type":
///   "module"`) is run through `require`, and its `require` of a plugin has
///   Node read the package.json nearest the file it runs, the symlink's
///   target: one that is no object, or whose `name` or `type` is no string,
///   is an "Invalid package config" there.
///
/// JSON that serde's `Value` cannot hold (a lone surrogate escape, nesting
/// past its limit) is declined too, though rolldown reads it: the cost is an
/// evaluation.
pub(super) fn config_load_fails(vite: &Path, real: &Path) -> Option<String> {
    let not_json = |path: PathBuf| format!("{} is not JSON", path.display());
    if let Err(path) = nearest_manifest(vite) {
        return Some(not_json(path));
    }
    let extension = vite.extension().and_then(|e| e.to_str()).unwrap_or("");
    let esm = match extension {
        "mjs" | "mts" => true,
        "cjs" | "cts" => false,
        // Vite's isFilePathESM: the nearest package.json it can load.
        _ => vite
            .parent()
            .and_then(oj_config::nearest_package_dir)
            .and_then(|dir| std::fs::read(dir.join("package.json")).ok())
            .and_then(|bytes| {
                let text = String::from_utf8_lossy(&bytes);
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                serde_json::from_str::<Value>(text).ok()
            })
            .is_some_and(|data| data.get("type").and_then(Value::as_str) == Some("module")),
    };
    if esm {
        return None;
    }
    match nearest_manifest(real) {
        Err(path) => Some(not_json(path)),
        Ok(None) => None,
        Ok(Some((path, data))) => {
            let text_or_absent = |key: &str| data.get(key).is_none_or(Value::is_string);
            (!data.is_object() || !text_or_absent("name") || !text_or_absent("type")).then(|| {
                format!(
                    "{} is no package config to Node, which a CommonJS config's require reads",
                    path.display()
                )
            })
        }
    }
}

#[cfg(test)]
pub(super) fn read_static(
    root: &Path,
    vite: &Path,
    command: &str,
    mode: &str,
) -> Result<Value, String> {
    let source =
        std::fs::read_to_string(vite).map_err(|e| format!("{} unreadable: {e}", vite.display()))?;
    read_source(root, vite, &source, command, mode)
}

/// [`read_static`] on `vite`'s text, read once by the caller.
fn read_source(
    root: &Path,
    vite: &Path,
    source: &str,
    command: &str,
    mode: &str,
) -> Result<Value, String> {
    let env = oj_env::get();
    if command != "serve" || mode != "development" {
        return Err(format!("{command} in {mode} mode, not a development serve"));
    }
    // A NODE_ENV the config would see changes Vite's resolution.
    if let Some(node_env) = env
        .knobs
        .node_env
        .as_deref()
        .filter(|v| *v != "development")
    {
        return Err(format!("NODE_ENV is {node_env}"));
    }
    // Vite appends these to `server.allowedHosts` (resolveServerOptions).
    if env
        .vars()
        .any(|(k, _)| k == "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS")
    {
        return Err("__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS is set".into());
    }
    let unreadable = |e: std::io::Error| format!("{} unreadable: {e}", vite.display());
    // Vite bundles the config from its real path, so `__dirname` and
    // `import.meta.dirname` are a symlinked config's target directory.
    let real = vite.canonicalize().map_err(unreadable)?;
    if let Some(reason) = config_load_fails(vite, &real) {
        return Err(reason);
    }
    let config = read_config(source, &real, command, mode).ok_or(
        "config is outside the literal shape (a statement, key or value only evaluation reads)",
    )?;
    // A Start app's config: the Start template, on its own toolchain.
    if config.start.is_some() {
        return super::static_start_config::read_plain(root, vite, &config);
    }
    if config.tailwind || config.tsconfig_paths {
        return Err(
            "tailwindcss() or tsConfigPaths() is listed without tanstackStart() (the template is a plain React app's)"
                .into(),
        );
    }
    if let Some(reason) = toolchain_mismatch(
        root,
        &[("vite", VITE), ("@vitejs/plugin-react", PLUGIN_REACT)],
    ) {
        return Err(reason);
    }
    if !config.react {
        return Err("react() is not listed in plugins".into());
    }
    if config.stylex_imported {
        if let Some(reason) = toolchain_mismatch(root, &[("@stylexjs/unplugin", STYLEX_UNPLUGIN)]) {
            return Err(reason);
        }
    }
    if config.tagger_imported {
        if let Some(reason) = toolchain_mismatch(root, &[("lovable-tagger", LOVABLE_TAGGER)]) {
            return Err(reason);
        }
    }
    let allow = fs_allow(root)?;

    let malformed = || "the template is malformed".to_string();
    let mut out: Value = serde_json::from_str(TEMPLATE).map_err(|_| malformed())?;
    let fields = out.as_object_mut().ok_or_else(malformed)?;
    let root_text = root.to_string_lossy().into_owned();
    fields.insert("envDir".into(), Value::String(root_text.clone()));
    fields.insert(
        "publicDir".into(),
        Value::String(root.join("public").to_string_lossy().into_owned()),
    );
    // Vite's default `cacheDir` (the config's own is outside the literal
    // shape, so evaluation reads it): `node_modules/.vite` under the nearest
    // package.json.
    fields.insert(
        "cacheDir".into(),
        Value::String(
            oj_config::cache_dir(&oj_config::OjConfig::default(), root)
                .to_string_lossy()
                .into_owned(),
        ),
    );
    fields.insert("fsAllow".into(), allow);
    fields.insert("port".into(), Value::from(config.port.unwrap_or(5173)));
    if let Some(host) = &config.host {
        insert_host(fields, host).ok_or_else(malformed)?;
    }
    let flags = fields
        .get_mut("serverFlags")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?;
    flags.insert("forwardConsole".into(), forward_console(|key| env.var(key)));
    if let Some(overlay) = config.hmr_overlay {
        flags.insert("hmr".into(), serde_json::json!({ "overlay": overlay }));
    }
    fields.insert("alias".into(), Value::Object(config.alias));
    // `resolve.dedupe` reaches every environment (Vite's resolveConfig fills
    // theirs from the top level); the extractor reads it back from each.
    let dedupe = Value::Array(config.dedupe.into_iter().map(Value::String).collect());
    let environment_dedupe = || {
        if dedupe.as_array().is_some_and(|d| d.is_empty()) {
            Value::Null
        } else {
            dedupe.clone()
        }
    };
    fields.insert("clientDedupe".into(), environment_dedupe());
    fields.insert("ssrDedupe".into(), environment_dedupe());
    fields.insert("dedupe".into(), dedupe);
    fields.insert(
        "stylex".into(),
        config
            .stylex
            .map(|options| serde_json::json!({ "options": options }))
            .unwrap_or(Value::Null),
    );
    // lovable-tagger listed in this serve: oj tags the elements itself, as
    // for TanStack Devtools' plugin (which only evaluation can ask what it
    // ignores). The tagger tags at run time, through a ref, and writes no
    // attribute, so the attribute oj writes in its stead leaves a file that
    // uses react-three-fiber alone (R3F reads a dashed prop as a nested path).
    fields.insert(
        "sourceTags".into(),
        if config.tagger {
            serde_json::json!({ "ignoreReactThree": true })
        } else {
            Value::Null
        },
    );
    fields.insert("reactRefresh".into(), Value::Bool(config.react));
    let _ = super::CONFIG_DEPS.set(vec![vite.to_path_buf()]);
    Ok(out)
}

/// Vite's default `server.forwardConsole`: on when it runs under a coding agent.
pub(super) fn forward_console<'a>(var: impl Fn(&str) -> Option<&'a str>) -> Value {
    if coding_agent(var) {
        serde_json::json!({ "unhandledErrors": true, "logLevels": ["error", "warn"] })
    } else {
        serde_json::json!({ "unhandledErrors": false, "logLevels": [] })
    }
}

/// std-env 4.3's agent detection as bundled in Vite 8. The engine child
/// inherits oj's stdout, so its TTY check sees the same terminal.
fn coding_agent<'a>(var: impl Fn(&str) -> Option<&'a str>) -> bool {
    use std::io::IsTerminal;
    let set = |key: &str| var(key).is_some_and(|v| !v.is_empty());
    let contains = |key: &str, needle: &str| var(key).is_some_and(|v| v.contains(needle));
    set("AI_AGENT")
        || [
            "CLAUDECODE",
            "CLAUDE_CODE",
            "REPL_ID",
            "GEMINI_CLI",
            "CODEX_SANDBOX",
            "CODEX_THREAD_ID",
            "OPENCODE",
            "AUGMENT_AGENT",
            "GOOSE_PROVIDER",
            "JUNIE_DATA",
            "JUNIE_SHIM_PATH",
            "COPILOT_AGENT",
            "COPILOT_CLI",
            "CURSOR_AGENT",
        ]
        .into_iter()
        .any(set)
        || contains("PATH", ".pi/agent")
        || contains("PATH", ".pi\\agent")
        || contains("EDITOR", "devin")
        || (contains("TERM_PROGRAM", "kiro") && !std::io::stdout().is_terminal())
}

#[derive(Default)]
pub(super) struct LiteralConfig {
    /// `react()` is listed: plugin-react's config hook is part of the template.
    pub(super) react: bool,
    pub(super) port: Option<u16>,
    pub(super) host: Option<String>,
    pub(super) alias: Map<String, Value>,
    /// `stylex.vite(options)`'s options, when the plugin is listed.
    pub(super) stylex: Option<Value>,
    /// `componentTagger()` is listed in this serve: oj's own source tags.
    pub(super) tagger: bool,
    /// `lovable-tagger` is imported, listed or not: the engine loads it.
    pub(super) tagger_imported: bool,
    /// `@stylexjs/unplugin` is imported, listed or not.
    pub(super) stylex_imported: bool,
    /// `server.hmr.overlay`.
    pub(super) hmr_overlay: Option<bool>,
    /// `resolve.dedupe`.
    pub(super) dedupe: Vec<String>,
    /// `tanstackStart()` is listed, with the options it was given: a
    /// TanStack Start app, whose template static_start_config fills.
    pub(super) start: Option<StartOptions>,
    /// `tailwindcss()` (`@tailwindcss/vite`) is listed.
    pub(super) tailwind: bool,
    /// `tsConfigPaths()` (`vite-tsconfig-paths`) is listed, with no
    /// option or a `projects` list alone.
    pub(super) tsconfig_paths: bool,
    /// The `projects` list `tsConfigPaths()` was given, as written (None
    /// for the bare call: the plugin's discovery).
    pub(super) tsconfig_paths_projects: Option<Vec<String>>,
}

/// The names a function config binds its `ConfigEnv` fields to
/// (`({ mode, command }) =>`), for the guards its plugin list may carry.
#[derive(Default)]
struct EnvNames {
    mode: Option<String>,
    command: Option<String>,
}

/// Local names the config's imports bound.
#[derive(Default)]
struct Bindings {
    define_config: Option<String>,
    react: Option<String>,
    stylex: Option<String>,
    tagger: Option<String>,
    path: Option<String>,
    tanstack_start: Option<String>,
    tailwind: Option<String>,
    tsconfig_paths: Option<String>,
}

impl Bindings {
    /// A name no import bound and no reader rule reads by name (`Boolean`),
    /// so binding it shadows nothing the reader takes for something else.
    fn fresh(&self, name: &str) -> bool {
        name != "Boolean"
            && [
                &self.define_config,
                &self.react,
                &self.stylex,
                &self.tagger,
                &self.path,
                &self.tanstack_start,
                &self.tailwind,
                &self.tsconfig_paths,
            ]
            .into_iter()
            .flatten()
            .all(|bound| bound != name)
    }
}

fn read_config(source: &str, file: &Path, command: &str, mode: &str) -> Option<LiteralConfig> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(file).ok()?;
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return None;
    }
    let dir = file.parent()?;
    let mut bindings = Bindings::default();
    let mut config = None;
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(import) => {
                if import.import_kind.is_type() {
                    continue;
                }
                bind_import(
                    &mut bindings,
                    import.source.value.as_str()?,
                    import.specifiers.as_deref()?,
                )?;
            }
            Statement::ExportDefaultDeclaration(export) if config.is_none() => {
                let value = export.declaration.as_expression()?;
                let (object, env) = config_object(value, &bindings)?;
                let mut read = read_object(object, &bindings, &env, (command, mode), dir)?;
                read.tagger_imported = bindings.tagger.is_some();
                read.stylex_imported = bindings.stylex.is_some();
                config = Some(read);
            }
            _ => return None,
        }
    }
    config
}

fn bind_import(
    bindings: &mut Bindings,
    source: &str,
    specifiers: &[ImportDeclarationSpecifier],
) -> Option<()> {
    let [specifier] = specifiers else {
        return None;
    };
    let local = specifier.local().name.to_string();
    if !bindings.fresh(&local) {
        return None;
    }
    let slot = match (source, specifier) {
        ("vite", ImportDeclarationSpecifier::ImportSpecifier(s)) => {
            let ModuleExportName::IdentifierName(name) = &s.imported else {
                return None;
            };
            if name.name != "defineConfig" {
                return None;
            }
            &mut bindings.define_config
        }
        ("@vitejs/plugin-react", ImportDeclarationSpecifier::ImportDefaultSpecifier(_)) => {
            &mut bindings.react
        }
        ("@stylexjs/unplugin", ImportDeclarationSpecifier::ImportDefaultSpecifier(_)) => {
            &mut bindings.stylex
        }
        ("@tanstack/react-start/plugin/vite", ImportDeclarationSpecifier::ImportSpecifier(s)) => {
            let ModuleExportName::IdentifierName(name) = &s.imported else {
                return None;
            };
            if name.name != "tanstackStart" {
                return None;
            }
            &mut bindings.tanstack_start
        }
        ("@tailwindcss/vite", ImportDeclarationSpecifier::ImportDefaultSpecifier(_)) => {
            &mut bindings.tailwind
        }
        ("vite-tsconfig-paths", ImportDeclarationSpecifier::ImportDefaultSpecifier(_)) => {
            &mut bindings.tsconfig_paths
        }
        ("lovable-tagger", ImportDeclarationSpecifier::ImportSpecifier(s)) => {
            let ModuleExportName::IdentifierName(name) = &s.imported else {
                return None;
            };
            if name.name != "componentTagger" {
                return None;
            }
            &mut bindings.tagger
        }
        (
            "path" | "node:path",
            ImportDeclarationSpecifier::ImportDefaultSpecifier(_)
            | ImportDeclarationSpecifier::ImportNamespaceSpecifier(_),
        ) => &mut bindings.path,
        _ => return None,
    };
    if slot.is_some() {
        return None;
    }
    *slot = Some(local);
    Some(())
}

fn is_binding(expr: &Expression, name: &Option<String>) -> bool {
    matches!((expr, name), (Expression::Identifier(id), Some(n)) if id.name == n.as_str())
}

/// The config object, and the env names a function config binds: an object,
/// `defineConfig(object)`, or either with a function in the object's place.
fn config_object<'a, 'b>(
    value: &'b Expression<'a>,
    bindings: &Bindings,
) -> Option<(&'b ObjectExpression<'a>, EnvNames)> {
    match value.without_parentheses() {
        Expression::ObjectExpression(obj) => Some((obj, EnvNames::default())),
        Expression::ArrowFunctionExpression(arrow) => function_config(arrow, bindings),
        Expression::CallExpression(call) if is_binding(&call.callee, &bindings.define_config) => {
            match call.arguments.as_slice() {
                [Argument::ObjectExpression(obj)] => Some((obj, EnvNames::default())),
                [Argument::ArrowFunctionExpression(arrow)] => function_config(arrow, bindings),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A function config's object and the names it binds: `() => ({...})`,
/// `({ mode, command }) => ({...})`, or a block whose one statement returns
/// the object. Anything else (async, a default, a rest, another parameter,
/// a second statement) returns None: evaluation's.
fn function_config<'a, 'b>(
    arrow: &'b ArrowFunctionExpression<'a>,
    bindings: &Bindings,
) -> Option<(&'b ObjectExpression<'a>, EnvNames)> {
    if arrow.r#async || arrow.params.rest.is_some() {
        return None;
    }
    let mut names = EnvNames::default();
    match arrow.params.items.as_slice() {
        [] => {}
        [param] => {
            if param.initializer.is_some() {
                return None;
            }
            let BindingPattern::ObjectPattern(pattern) = &param.pattern else {
                return None;
            };
            if pattern.rest.is_some() {
                return None;
            }
            for property in &pattern.properties {
                if property.computed {
                    return None;
                }
                let PropertyKey::StaticIdentifier(key) = &property.key else {
                    return None;
                };
                let BindingPattern::BindingIdentifier(local) = &property.value else {
                    return None;
                };
                // A parameter named as an import shadows it in the body.
                if !bindings.fresh(&local.name) {
                    return None;
                }
                let slot = match key.name.as_str() {
                    "mode" => &mut names.mode,
                    "command" => &mut names.command,
                    _ => return None,
                };
                if slot.is_some() {
                    return None;
                }
                *slot = Some(local.name.to_string());
            }
        }
        _ => return None,
    }
    let body = match &arrow.body {
        ArrowFunctionBody::FunctionBody(body) => {
            if !body.directives.is_empty() {
                return None;
            }
            let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
                return None;
            };
            ret.argument.as_ref()?
        }
        other => other.as_expression()?,
    };
    let Expression::ObjectExpression(obj) = body.without_parentheses() else {
        return None;
    };
    Some((obj, names))
}

/// `mode === "development"` (also `!==`, `==`, `!=`, either side first) on
/// a name the config bound to `mode` or `command`: whether it holds for
/// this serve. None: not such a condition.
fn env_condition(expr: &Expression, env: &EnvNames, (command, mode): (&str, &str)) -> Option<bool> {
    let Expression::BinaryExpression(binary) = expr.without_parentheses() else {
        return None;
    };
    let equal = match binary.operator {
        BinaryOperator::StrictEquality | BinaryOperator::Equality => true,
        BinaryOperator::StrictInequality | BinaryOperator::Inequality => false,
        _ => return None,
    };
    let (name, literal) = match (
        binary.left.without_parentheses(),
        binary.right.without_parentheses(),
    ) {
        (Expression::Identifier(id), Expression::StringLiteral(s))
        | (Expression::StringLiteral(s), Expression::Identifier(id)) => {
            (id.name.as_str(), s.value.as_str()?)
        }
        _ => return None,
    };
    let actual = if env.mode.as_deref() == Some(name) {
        mode
    } else if env.command.as_deref() == Some(name) {
        command
    } else {
        return None;
    };
    Some((actual == literal) == equal)
}

/// Each property of a plain object literal, by its static key. A repeated
/// key (JavaScript keeps the last) and `__proto__` (which sets the prototype
/// instead of a property) are declined.
pub(super) fn properties<'a, 'b>(
    obj: &'b ObjectExpression<'a>,
) -> Option<Vec<(String, &'b Expression<'a>)>> {
    let mut seen = std::collections::HashSet::new();
    obj.properties
        .iter()
        .map(|prop| {
            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                return None;
            };
            if p.kind != PropertyKind::Init || p.method || p.computed || p.shorthand {
                return None;
            }
            let key = match &p.key {
                PropertyKey::StaticIdentifier(id) => id.name.to_string(),
                PropertyKey::StringLiteral(s) => s.value.as_str()?.to_string(),
                _ => return None,
            };
            if key == "__proto__" || !seen.insert(key.clone()) {
                return None;
            }
            Some((key, &p.value))
        })
        .collect()
}

fn read_object(
    obj: &ObjectExpression,
    bindings: &Bindings,
    env: &EnvNames,
    serve: (&str, &str),
    dir: &Path,
) -> Option<LiteralConfig> {
    let mut config = LiteralConfig::default();
    for (key, value) in properties(obj)? {
        match key.as_str() {
            "plugins" => read_plugins(value, bindings, env, serve, &mut config)?,
            "server" => {
                let Expression::ObjectExpression(server) = value else {
                    return None;
                };
                for (key, value) in properties(server)? {
                    match (key.as_str(), value) {
                        ("port", Expression::NumericLiteral(n)) => {
                            if n.value.fract() != 0.0 || !(0.0..=65535.0).contains(&n.value) {
                                return None;
                            }
                            config.port = Some(n.value as u16);
                        }
                        ("host", Expression::StringLiteral(h)) => {
                            let host = h.value.as_str()?;
                            if host.is_empty() {
                                return None;
                            }
                            config.host = Some(host.to_string());
                        }
                        // The overlay flag reaches the served client; any
                        // other hmr option (a port, a host) is evaluation's.
                        ("hmr", Expression::ObjectExpression(hmr)) => {
                            for (key, value) in properties(hmr)? {
                                let ("overlay", Expression::BooleanLiteral(b)) =
                                    (key.as_str(), value)
                                else {
                                    return None;
                                };
                                config.hmr_overlay = Some(b.value);
                            }
                        }
                        _ => return None,
                    }
                }
            }
            "resolve" => {
                let Expression::ObjectExpression(resolve) = value else {
                    return None;
                };
                for (key, value) in properties(resolve)? {
                    match (key.as_str(), value) {
                        ("alias", Expression::ObjectExpression(alias)) => {
                            for (find, replacement) in properties(alias)? {
                                let (find, target) =
                                    normalize_alias(find, path_value(replacement, bindings, dir)?);
                                // Vite's resolved list keeps the first of a key, as
                                // vite-extract.mjs does.
                                config.alias.entry(find).or_insert(Value::String(target));
                            }
                        }
                        ("dedupe", Expression::ArrayExpression(list)) => {
                            config.dedupe = list
                                .elements
                                .iter()
                                .map(|element| match element.as_expression()? {
                                    Expression::StringLiteral(s) => {
                                        s.value.as_str().map(str::to_string)
                                    }
                                    _ => None,
                                })
                                .collect::<Option<_>>()?;
                        }
                        _ => return None,
                    }
                }
            }
            "logLevel" if matches!(value, Expression::StringLiteral(_)) => {}
            "clearScreen" if matches!(value, Expression::BooleanLiteral(_)) => {}
            _ => return None,
        }
    }
    Some(config)
}

/// The plugin list: each entry a call of a plugin this reader knows, on its
/// own or behind a guard on `mode` or `command` (`mode === "development" &&
/// componentTagger()`), the list bare or ending in `.filter(Boolean)`. A
/// guarded entry whose guard does not hold is as absent, which is what Vite
/// makes of a falsy entry, filtered or not.
fn read_plugins(
    value: &Expression,
    bindings: &Bindings,
    env: &EnvNames,
    serve: (&str, &str),
    config: &mut LiteralConfig,
) -> Option<()> {
    let list = match value.without_parentheses() {
        Expression::ArrayExpression(list) => list,
        Expression::CallExpression(call) => {
            let Expression::StaticMemberExpression(member) = &call.callee else {
                return None;
            };
            if member.property.name != "filter"
                || !matches!(call.arguments.as_slice(), [Argument::Identifier(id)] if id.name == "Boolean")
            {
                return None;
            }
            let Expression::ArrayExpression(list) = member.object.without_parentheses() else {
                return None;
            };
            list
        }
        _ => return None,
    };
    for element in &list.elements {
        let element = element.as_expression()?.without_parentheses();
        let (listed, call) = match element {
            Expression::LogicalExpression(logical) if logical.operator == LogicalOperator::And => {
                (env_condition(&logical.left, env, serve)?, &logical.right)
            }
            other => (true, other),
        };
        let Expression::CallExpression(call) = call.without_parentheses() else {
            return None;
        };
        if is_binding(&call.callee, &bindings.react) {
            if !call.arguments.is_empty() || config.react {
                return None;
            }
            config.react = listed;
            continue;
        }
        if is_binding(&call.callee, &bindings.tagger) {
            if !call.arguments.is_empty() || config.tagger {
                return None;
            }
            config.tagger = listed;
            continue;
        }
        if is_binding(&call.callee, &bindings.tanstack_start) {
            if config.start.is_some() {
                return None;
            }
            let options = match call.arguments.as_slice() {
                [] => StartOptions::default(),
                [Argument::ObjectExpression(obj)] => {
                    super::static_start_config::read_start_options(obj)?
                }
                _ => return None,
            };
            if listed {
                config.start = Some(options);
            }
            continue;
        }
        if is_binding(&call.callee, &bindings.tailwind) {
            if !call.arguments.is_empty() || config.tailwind {
                return None;
            }
            config.tailwind = listed;
            continue;
        }
        if is_binding(&call.callee, &bindings.tsconfig_paths) {
            let projects = tsconfig_paths_projects(call.arguments.as_slice())?;
            if config.tsconfig_paths {
                return None;
            }
            if listed {
                config.tsconfig_paths = true;
                config.tsconfig_paths_projects = projects;
            }
            continue;
        }
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        if !is_binding(&member.object, &bindings.stylex)
            || member.property.name != "vite"
            || config.stylex.is_some()
        {
            return None;
        }
        let options = match call.arguments.as_slice() {
            [] => Value::Object(Map::new()),
            [Argument::ObjectExpression(obj)] => json_object(obj)?,
            _ => return None,
        };
        if listed {
            config.stylex = Some(options);
        }
    }
    Some(())
}

/// `tsConfigPaths()`'s arguments the reader reads: none (Some(None): the
/// plugin discovers its projects), or `{ projects: [...] }` alone with
/// string literals (the projects, as written, which replace the plugin's
/// discovery). Any other option: None.
fn tsconfig_paths_projects(arguments: &[Argument]) -> Option<Option<Vec<String>>> {
    match arguments {
        [] => Some(None),
        [Argument::ObjectExpression(obj)] => {
            let props = properties(obj)?;
            match props.as_slice() {
                [(key, Expression::ArrayExpression(projects))] if key == "projects" => projects
                    .elements
                    .iter()
                    .map(|element| match element.as_expression() {
                        Some(Expression::StringLiteral(s)) => s.value.as_str().map(str::to_string),
                        _ => None,
                    })
                    .collect::<Option<Vec<String>>>()
                    .map(Some),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A string `server.host` as Vite resolves it: `preview.host` inherits it,
/// and getAdditionalAllowedHosts adds it once for the server and once for
/// the preview to `server.allowedHosts` and `preview.allowedHosts`, which by
/// default are one shared array, so each push lands in both.
pub(super) fn insert_host(fields: &mut Map<String, Value>, host: &str) -> Option<()> {
    let host = Value::String(host.to_string());
    let shared = Value::Array(vec![host.clone(); 4]);
    fields.insert("host".into(), host.clone());
    fields.insert("allowedHosts".into(), shared.clone());
    let preview = fields.get_mut("preview")?.as_object_mut()?;
    preview.insert("host".into(), host);
    preview.insert("allowedHosts".into(), shared);
    Some(())
}

/// A JSON-shaped literal: what `JSON.stringify` of it would carry.
fn json_literal(expr: &Expression) -> Option<Value> {
    Some(match expr {
        Expression::StringLiteral(s) => Value::String(s.value.as_str()?.to_string()),
        Expression::BooleanLiteral(b) => Value::Bool(b.value),
        Expression::NullLiteral(_) => Value::Null,
        Expression::NumericLiteral(n) => number(n.value)?,
        Expression::ArrayExpression(list) => Value::Array(
            list.elements
                .iter()
                .map(|e| json_literal(e.as_expression()?))
                .collect::<Option<_>>()?,
        ),
        Expression::ObjectExpression(obj) => json_object(obj)?,
        _ => return None,
    })
}

/// A number as `JSON.stringify` writes it: whole numbers without a fraction,
/// so they read back as integers.
fn number(value: f64) -> Option<Value> {
    const SAFE: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && value.abs() <= SAFE {
        return Some(Value::from(value as i64));
    }
    serde_json::Number::from_f64(value).map(Value::Number)
}

/// Vite's `normalizeSingleAlias`: a trailing `/` is dropped from both sides
/// when both have one.
fn normalize_alias(find: String, replacement: String) -> (String, String) {
    match (find.strip_suffix('/'), replacement.strip_suffix('/')) {
        (Some(f), Some(r)) => (f.to_string(), r.to_string()),
        _ => (find, replacement),
    }
}

fn json_object(obj: &ObjectExpression) -> Option<Value> {
    Some(Value::Object(
        properties(obj)?
            .into_iter()
            .map(|(k, v)| Some((k, json_literal(v)?)))
            .collect::<Option<_>>()?,
    ))
}

/// A string, or `path.resolve(dirname, "...")` against the config's directory.
fn path_value(expr: &Expression, bindings: &Bindings, dir: &Path) -> Option<String> {
    match expr {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::CallExpression(call) => {
            let Expression::StaticMemberExpression(callee) = &call.callee else {
                return None;
            };
            if !is_binding(&callee.object, &bindings.path) || callee.property.name != "resolve" {
                return None;
            }
            let mut out = PathBuf::new();
            for arg in &call.arguments {
                let segment = match arg.as_expression()? {
                    Expression::Identifier(id) if id.name == "__dirname" => dir.to_path_buf(),
                    Expression::StaticMemberExpression(m)
                        if m.property.name == "dirname"
                            && matches!(&m.object, Expression::ImportMeta(_)) =>
                    {
                        dir.to_path_buf()
                    }
                    Expression::StringLiteral(s) => PathBuf::from(s.value.as_str()?),
                    _ => return None,
                };
                out.push(segment);
            }
            // path.resolve falls back to the cwd for a relative result.
            out.is_absolute()
                .then(|| normalize(&out).to_string_lossy().into_owned())
        }
        _ => None,
    }
}

/// Node's `path.normalize` for an absolute path: `.` and `..` folded, no
/// trailing separator, no symlinks read.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Why the installed toolchain is not one the template was taken from: the
/// first package in `pinned` whose installed version is none of those
/// listed for it, or None.
fn toolchain_mismatch(root: &Path, pinned: &[(&str, &[&str])]) -> Option<String> {
    pinned
        .iter()
        .find_map(|&(name, want)| match installed_version(root, name) {
            Some(found) if want.contains(&found.as_str()) => None,
            Some(found) => Some(format!(
                "{name} {found} installed, the template is for {}",
                one_of(want)
            )),
            None if root.ancestors().any(|dir| {
                dir.join("node_modules")
                    .join(name)
                    .join("package.json")
                    .is_file()
            }) =>
            {
                Some(format!("{name}'s package.json has no readable version"))
            }
            None => Some(format!(
                "{name} not installed, the template is for {}",
                one_of(want)
            )),
        })
}

/// `8.3.5`, `8.3.5 or 8.3.8`, `a, b or c`.
pub(super) fn one_of(versions: &[&str]) -> String {
    match versions {
        [] => String::new(),
        [one] => (*one).to_string(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

/// The version in `node_modules/<name>/package.json`, looked up from `root`
/// the way Node resolves a bare package: the nearest one is the package, a
/// farther copy is not read in its place when it has no readable version.
fn installed_version(root: &Path, name: &str) -> Option<String> {
    let nearest = root
        .ancestors()
        .map(|dir| dir.join("node_modules").join(name).join("package.json"))
        .find(|file| file.is_file())?;
    let text = std::fs::read_to_string(nearest).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    json.get("version")?.as_str().map(str::to_string)
}

/// Vite's default `server.fs.allow` (resolveServerOptions): the workspace
/// root, plus Vite's own client directory when the root does not hold it.
/// Declined for Yarn PnP and pnpm virtual-store layouts, which add more.
pub(super) fn fs_allow(root: &Path) -> Result<Value, String> {
    let workspace = search_for_workspace_root(root);
    let package_root = search_for_package_root(root);
    if package_root.join(".pnp.cjs").exists() || package_root.join(".pnp.js").exists() {
        return Err("a Yarn PnP install adds to server.fs.allow".into());
    }
    if workspace.join("node_modules/.modules.yaml").exists() {
        return Err("a pnpm install (node_modules/.modules.yaml) adds to server.fs.allow".into());
    }
    let vite = root
        .ancestors()
        .map(|dir| dir.join("node_modules/vite"))
        .find(|dir| dir.join("package.json").is_file())
        .and_then(|dir| dir.canonicalize().ok())
        .ok_or("node_modules/vite does not resolve")?;
    let client = vite.join("dist/client");
    let mut allow = vec![workspace.to_string_lossy().into_owned()];
    let client = client.to_string_lossy().into_owned();
    if !allow.iter().any(|dir| is_parent_directory(dir, &client)) {
        allow.push(client);
    }
    Ok(Value::Array(allow.into_iter().map(Value::String).collect()))
}

/// Vite's `isParentDirectory`, case-folded where the file system usually is.
fn is_parent_directory(dir: &str, file: &str) -> bool {
    let dir = if dir.ends_with('/') {
        dir.to_string()
    } else {
        format!("{dir}/")
    };
    file.starts_with(&dir)
        || (cfg!(any(target_os = "macos", windows))
            && file.to_lowercase().starts_with(&dir.to_lowercase()))
}

/// Vite's `searchForPackageRoot`: the nearest directory with a package.json.
pub(super) fn search_for_package_root(current: &Path) -> PathBuf {
    current
        .ancestors()
        .find(|dir| dir.join("package.json").exists())
        .unwrap_or(current)
        .to_path_buf()
}

/// Vite's `searchForWorkspaceRoot` (server/searchRoot.ts).
fn search_for_workspace_root(current: &Path) -> PathBuf {
    let declares = |dir: &Path, file: &str, key: &str| {
        std::fs::read_to_string(dir.join(file))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|json| json.get(key).is_some_and(is_truthy))
    };
    current
        .ancestors()
        .find(|dir| {
            dir.join("pnpm-workspace.yaml").exists()
                || dir.join("lerna.json").exists()
                || declares(dir, "package.json", "workspaces")
                || declares(dir, "deno.json", "workspace")
                || declares(dir, "deno.jsonc", "workspace")
        })
        .map(Path::to_path_buf)
        .unwrap_or_else(|| search_for_package_root(current))
}

/// JavaScript truthiness of a parsed JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        installed_version, read_static, toolchain_mismatch, LOVABLE_TAGGER, PLUGIN_REACT, VITE,
    };

    fn install(root: &std::path::Path, name: &str, version: &str) {
        let dir = root.join("node_modules").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"{name}","version":"{version}"}}"#),
        )
        .unwrap();
    }

    /// A decline must say which package moved, or a patch release silently
    /// sends every app back to the engine.
    #[test]
    fn a_version_decline_names_the_package_and_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        install(root, "vite", "8.3.5");
        install(root, "@vitejs/plugin-react", "6.1.3");
        let pinned: [(&str, &[&str]); 3] = [
            ("vite", &["8.3.5", "8.3.8"]),
            ("@vitejs/plugin-react", &["6.0.5", "6.1.2"]),
            ("absent", &["1.0.0"]),
        ];
        assert_eq!(
            toolchain_mismatch(root, &pinned).as_deref(),
            Some("@vitejs/plugin-react 6.1.3 installed, the template is for 6.0.5 or 6.1.2")
        );
        assert_eq!(
            toolchain_mismatch(root, &pinned[2..]).as_deref(),
            Some("absent not installed, the template is for 1.0.0")
        );
        assert_eq!(toolchain_mismatch(root, &pinned[..1]), None);
        install(root, "vite", "8.3.8");
        assert_eq!(toolchain_mismatch(root, &pinned[..1]), None);
        install(root, "vite", "8.3.9");
        assert_eq!(
            toolchain_mismatch(root, &pinned[..1]).as_deref(),
            Some("vite 8.3.9 installed, the template is for 8.3.5 or 8.3.8")
        );
        assert_eq!(super::one_of(&["a", "b", "c"]), "a, b or c");
    }

    /// Every decline after the version gate names the check that failed,
    /// pnpm's install layout included.
    #[test]
    fn a_decline_names_the_check_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        install(&root, "vite", VITE[0]);
        install(&root, "@vitejs/plugin-react", PLUGIN_REACT[0]);
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let config = root.join("vite.config.mjs");
        let decline = |source: &str| {
            std::fs::write(&config, source).unwrap();
            read_static(&root, &config, "serve", "development").err()
        };
        let react = "import react from \"@vitejs/plugin-react\";\n";

        assert_eq!(
            decline(&format!(
                "{react}export default {{ server: {{ port: 3000 }} }};\n"
            ))
            .as_deref(),
            Some("react() is not listed in plugins")
        );
        assert!(decline(&format!(
            "{react}export default {{ plugins: [react()], server: {{ host: true }} }};\n"
        ))
        .is_some_and(|r| r.starts_with("config is outside the literal shape")));
        // `assetsInclude` is the engine's to read (vite-extract.mjs
        // extracts globs and RegExps); the template answers `null` for a
        // config that sets none, as the extractor does.
        assert!(decline(&format!(
            "{react}export default {{ plugins: [react()], assetsInclude: [\"**/*.gltf\"] }};\n"
        ))
        .is_some_and(|r| r.starts_with("config is outside the literal shape")));
        let literal = format!("{react}export default {{ plugins: [react()] }};\n");
        assert_eq!(decline(&literal), None);
        let out = read_static(&root, &config, "serve", "development").unwrap();
        assert_eq!(
            out.get("assetsInclude"),
            Some(&serde_json::Value::Null),
            "the output names assetsInclude as the extractor does for a config without one"
        );
        std::fs::write(root.join("node_modules/.modules.yaml"), "").unwrap();
        assert_eq!(
            decline(&literal).as_deref(),
            Some("a pnpm install (node_modules/.modules.yaml) adds to server.fs.allow")
        );
        assert_eq!(
            read_static(&root, &config, "build", "production")
                .err()
                .as_deref(),
            Some("build in production mode, not a development serve")
        );

        std::fs::write(root.join("node_modules/vite/package.json"), "{").unwrap();
        assert_eq!(
            decline(&literal).as_deref(),
            Some("vite's package.json has no readable version")
        );
    }

    /// A root with the react-app toolchain's versions (none of the packages
    /// themselves: the reader looks at versions alone).
    fn react_root() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        install(&root, "vite", "8.3.8");
        install(&root, "@vitejs/plugin-react", "6.0.5");
        install(&root, "lovable-tagger", "1.3.4");
        std::fs::create_dir_all(root.join("node_modules/vite/dist/client")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        (dir, root)
    }

    const REACT_APP_CONFIG: &str = r#"import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import path from "path";
import { componentTagger } from "lovable-tagger";

// https://vitejs.dev/config/
export default defineConfig(({ mode }) => ({
  server: {
    host: "::",
    port: 8080,
    hmr: {
      overlay: false,
    },
  },
  plugins: [react(), mode === "development" && componentTagger()].filter(Boolean),
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
    dedupe: ["react", "react-dom", "react/jsx-runtime", "react/jsx-dev-runtime", "@tanstack/react-query", "@tanstack/query-core"],
  },
}));
"#;

    /// A plain React app's config, read on its toolchain: every value it sets
    /// lands where the extractor puts it.
    #[test]
    fn the_react_app_config_reads_as_its_values() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        std::fs::write(&config, REACT_APP_CONFIG).unwrap();
        let out = read_static(&root, &config, "serve", "development").unwrap();
        assert_eq!(out["port"], 8080);
        assert_eq!(out["host"], "::");
        assert_eq!(
            out["serverFlags"]["hmr"],
            serde_json::json!({ "overlay": false })
        );
        let dedupe = serde_json::json!([
            "react",
            "react-dom",
            "react/jsx-runtime",
            "react/jsx-dev-runtime",
            "@tanstack/react-query",
            "@tanstack/query-core"
        ]);
        assert_eq!(out["dedupe"], dedupe);
        assert_eq!(out["clientDedupe"], dedupe);
        assert_eq!(out["ssrDedupe"], dedupe);
        assert_eq!(
            out["alias"]["@"],
            root.join("src").to_string_lossy().as_ref()
        );
        assert_eq!(
            out["sourceTags"],
            serde_json::json!({ "ignoreReactThree": false })
        );
        assert_eq!(out["activePlugins"], 0);
        assert_eq!(out["stylex"], serde_json::Value::Null);
    }

    /// Each shape of the function config and the plugin list the reader
    /// accepts, and what it reads from it.
    #[test]
    fn the_function_config_shapes_read() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        let read = |source: &str| {
            std::fs::write(&config, source).unwrap();
            read_static(&root, &config, "serve", "development")
        };
        let react = "import react from \"@vitejs/plugin-react\";\n";
        let tagger = "import { componentTagger } from \"lovable-tagger\";\n";
        let define = "import { defineConfig } from \"vite\";\n";
        let tagged = serde_json::json!({ "ignoreReactThree": false });
        let shapes: &[(&str, bool, Option<u16>)] = &[
            // (config, the tagger is active, server.port)
            ("export default () => ({ plugins: [react(), componentTagger()] });\n", true, None),
            ("export default ({ mode }) => ({ plugins: [react(), mode === \"development\" && componentTagger()] });\n", true, None),
            ("export default ({ mode }) => ({ plugins: [react(), mode !== \"development\" && componentTagger()] });\n", false, None),
            ("export default ({ mode }) => ({ plugins: [react(), mode == \"development\" && componentTagger()] });\n", true, None),
            ("export default ({ mode }) => ({ plugins: [react(), mode != \"production\" && componentTagger()] });\n", true, None),
            ("export default ({ mode }) => ({ plugins: [react(), \"development\" === mode && componentTagger()] });\n", true, None),
            ("export default ({ command }) => ({ plugins: [react(), command === \"serve\" && componentTagger()] });\n", true, None),
            ("export default ({ command }) => ({ plugins: [react(), command === \"build\" && componentTagger()] });\n", false, None),
            ("export default ({ command, mode }) => ({ plugins: [command === \"serve\" && react(), mode === \"development\" && componentTagger()], server: { port: 3000 } });\n", true, Some(3000)),
            ("export default ({ mode }) => { return { plugins: [react(), (mode === \"development\") && componentTagger()].filter(Boolean) }; };\n", true, None),
            ("export default defineConfig(({ mode: m }) => ({ plugins: [react(), m === \"development\" && componentTagger()] }));\n", true, None),
            ("export default defineConfig(() => ({ plugins: [react()], server: { port: 4000 } }));\n", false, Some(4000)),
            ("export default defineConfig({ plugins: [react(), componentTagger()].filter(Boolean) });\n", true, None),
            ("export default { plugins: ([react(), componentTagger()]).filter(Boolean) };\n", true, None),
            ("export default (({ mode }) => ({ plugins: [react(), mode === \"development\" && componentTagger()] }));\n", true, None),
        ];
        for (shape, active, port) in shapes {
            let out = read(&format!("{define}{react}{tagger}{shape}"))
                .unwrap_or_else(|reason| panic!("declined ({reason}):\n{shape}"));
            assert_eq!(
                out["sourceTags"],
                if *active {
                    tagged.clone()
                } else {
                    serde_json::Value::Null
                },
                "{shape}"
            );
            assert_eq!(out["port"], port.unwrap_or(5173), "{shape}");
            assert_eq!(out["activePlugins"], 0, "{shape}");
        }
    }

    /// react() behind a guard that does not hold is no plugin-react: the
    /// template counts on its config hook, so the config is evaluation's.
    #[test]
    fn react_behind_a_false_guard_is_not_listed() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.mjs");
        std::fs::write(
            &config,
            "import react from \"@vitejs/plugin-react\";\nexport default ({ mode }) => ({ plugins: [mode === \"production\" && react()] });\n",
        )
        .unwrap();
        assert_eq!(
            read_static(&root, &config, "serve", "development")
                .err()
                .as_deref(),
            Some("react() is not listed in plugins")
        );
    }

    /// The shapes near the accepted ones that stay evaluation's, each
    /// declined as outside the literal shape (not as malformed, not read
    /// with a value guessed).
    #[test]
    fn the_shapes_beside_the_accepted_ones_are_declined() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        let decline = |source: &str| {
            std::fs::write(&config, source).unwrap();
            read_static(&root, &config, "serve", "development").err()
        };
        let react = "import react from \"@vitejs/plugin-react\";\n";
        let tagger = "import { componentTagger } from \"lovable-tagger\";\n";
        let outside = [
            // the function
            "export default async ({ mode }) => ({ plugins: [react(), componentTagger()] });\n",
            "export default (env) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ mode, isSsrBuild }) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ mode = \"x\" }) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ mode, ...rest }) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ mode }, extra) => ({ plugins: [react(), componentTagger()] });\n",
            "export default (...args) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ [\"mode\"]: m }) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ mode: { length } }) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ mode, mode: again }) => ({ plugins: [react(), componentTagger()] });\n",
            "export default ({ mode }) => { \"use strict\"; return { plugins: [react(), componentTagger()] }; };\n",
            "export default ({ mode }) => { const p = []; return { plugins: [react(), componentTagger()] }; };\n",
            "export default ({ mode }) => { return; };\n",
            "export default ({ mode }) => { if (mode) return { plugins: [react()] }; return {}; };\n",
            "export default function ({ mode }) { return { plugins: [react(), componentTagger()] }; }\n",
            "export default ({ mode }) => ({ plugins: [react(), componentTagger()], define: { M: JSON.stringify(mode) } });\n",
            "export default ({ mode }) => ({ plugins: [react(), componentTagger()], mode });\n",
            // the guard
            "export default ({ mode }) => ({ plugins: [react(), mode && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), !mode && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === \"development\" || componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === \"development\" ?? componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === \"development\" ? componentTagger() : null] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === \"development\" && mode === \"development\" && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode > \"a\" && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === 1 && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === `development` && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === process.env.MODE && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), other === \"development\" && componentTagger()] });\n",
            "export default ({ command }) => ({ plugins: [react(), mode === \"development\" && componentTagger()] });\n",
            "export default () => ({ plugins: [react(), mode === \"development\" && componentTagger()] });\n",
            "export default ({ mode }) => ({ plugins: [react(), mode === \"development\" && (mode === \"development\" && componentTagger())] });\n",
            "export default ({ mode }) => ({ plugins: [react(), (mode === \"development\" && componentTagger)()] });\n",
            // the list
            "export default { plugins: [react(), componentTagger()].filter((p) => p) };\n",
            "export default { plugins: [react(), componentTagger()].filter(Boolean, this) };\n",
            "export default { plugins: [react(), componentTagger()].filter() };\n",
            "export default { plugins: [react(), componentTagger()].flat() };\n",
            "export default { plugins: [react(), componentTagger()].filter(Boolean).filter(Boolean) };\n",
            "export default { plugins: [react(), componentTagger(), ...more] };\n",
            "export default { plugins: [react(), , componentTagger()] };\n",
            "export default { plugins: [react(), [componentTagger()]] };\n",
            "export default { plugins: [react(), componentTagger] };\n",
            "export default { plugins: [react(), componentTagger({ jsxSource: false })] };\n",
            "export default { plugins: [react(), componentTagger(), componentTagger()] };\n",
            "export default { plugins: [react(), react()] };\n",
            "export default { plugins: [react(), componentTagger?.()] };\n",
            "export default { plugins: [react(), await componentTagger()] };\n",
            // the imports
            "export default { plugins: [react(), tag()] };\n",
            // hmr and dedupe
            "export default { plugins: [react()], server: { hmr: { overlay: false, port: 1 } } };\n",
            "export default { plugins: [react()], server: { hmr: { overlay: \"no\" } } };\n",
            "export default { plugins: [react()], server: { hmr: false } };\n",
            "export default { plugins: [react()], server: { hmr: true } };\n",
            "export default { plugins: [react()], resolve: { dedupe: [\"react\", 1] } };\n",
            "export default { plugins: [react()], resolve: { dedupe: \"react\" } };\n",
            "export default { plugins: [react()], resolve: { dedupe: [...base] } };\n",
            "export default { plugins: [react()], resolve: { dedupe: [`react`] } };\n",
            "export default { plugins: [react()], resolve: { preserveSymlinks: true } };\n",
        ];
        for source in outside {
            let reason = decline(&format!("{react}{tagger}{source}"));
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with("config is outside the literal shape")),
                "{source}: {reason:?}"
            );
        }
        // An import the reader does not know, lovable-tagger's default or
        // another of its exports included.
        for import in [
            "import tagger from \"lovable-tagger\";\n",
            "import { other } from \"lovable-tagger\";\n",
            "import * as tagger from \"lovable-tagger\";\n",
            "import { componentTagger, other } from \"lovable-tagger\";\n",
        ] {
            let reason = decline(&format!(
                "{react}{import}export default {{ plugins: [react()] }};\n"
            ));
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with("config is outside the literal shape")),
                "{import}: {reason:?}"
            );
        }
        // A name bound twice, or `Boolean` bound: what the reader would take
        // for one thing the engine runs as another.
        for shadowed in [
            "import react from \"@vitejs/plugin-react\";\nexport default ({ mode: react }) => ({ plugins: [react()] });\n",
            "import react from \"@vitejs/plugin-react\";\nimport path from \"path\";\nexport default ({ mode: path }) => ({ plugins: [react()], resolve: { alias: { \"@\": path.resolve(__dirname, \"./src\") } } });\n",
            "import react from \"@vitejs/plugin-react\";\nimport { componentTagger as react } from \"lovable-tagger\";\nexport default () => ({ plugins: [react()] });\n",
            "import react from \"@vitejs/plugin-react\";\nimport Boolean from \"path\";\nexport default { plugins: [react()].filter(Boolean) };\n",
            "import react from \"@vitejs/plugin-react\";\nexport default ({ mode: Boolean }) => ({ plugins: [react(), Boolean === \"development\" && react()].filter(Boolean) });\n",
            "import Boolean from \"@vitejs/plugin-react\";\nexport default { plugins: [Boolean()] };\n",
        ] {
            let reason = decline(shadowed);
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with("config is outside the literal shape")),
                "{shadowed}: {reason:?}"
            );
        }
    }

    /// The engine imports `@stylexjs/unplugin` whenever the config does, listed
    /// or not: an import with no install is the engine's.
    #[test]
    fn the_stylex_import_needs_an_install_on_the_list() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        std::fs::write(
            &config,
            "import { defineConfig } from \"vite\";\nimport react from \"@vitejs/plugin-react\";\nimport stylex from \"@stylexjs/unplugin\";\nexport default defineConfig(({ mode }) => ({ plugins: [react(), mode === \"production\" && stylex.vite()] }));\n",
        )
        .unwrap();
        assert_eq!(
            read_static(&root, &config, "serve", "development")
                .err()
                .as_deref(),
            Some("@stylexjs/unplugin not installed, the template is for 0.19.2")
        );
        install(&root, "@stylexjs/unplugin", "0.19.2");
        assert!(read_static(&root, &config, "serve", "development").is_ok());
    }

    /// The tagger listed in a serve turns oj's source tags on, with
    /// react-three-fiber files left alone (the tagger wrote no attribute to
    /// trip them); a build and a production serve are not the reader's at all.
    #[test]
    fn the_tagger_turns_source_tags_on_in_a_development_serve_only() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        std::fs::write(&config, REACT_APP_CONFIG).unwrap();
        assert_eq!(
            read_static(&root, &config, "serve", "development").unwrap()["sourceTags"],
            serde_json::json!({ "ignoreReactThree": true })
        );
        assert_eq!(
            read_static(&root, &config, "serve", "production")
                .err()
                .as_deref(),
            Some("serve in production mode, not a development serve")
        );
        assert_eq!(
            read_static(&root, &config, "build", "development")
                .err()
                .as_deref(),
            Some("build in development mode, not a development serve")
        );
        assert_eq!(
            read_static(&root, &config, "serve", "staging")
                .err()
                .as_deref(),
            Some("serve in staging mode, not a development serve")
        );
    }

    /// The engine imports `lovable-tagger` whenever the config does, guard or
    /// not: an import with no install, or a version off the list, is the
    /// engine's; a version on the list reads, and a config that never imports
    /// the package reads whatever is installed.
    #[test]
    fn the_tagger_import_needs_an_install_on_the_list() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        std::fs::write(&config, REACT_APP_CONFIG).unwrap();
        let declined = || {
            read_static(&root, &config, "serve", "development")
                .err()
                .unwrap_or_default()
        };
        let want = "the template is for 1.3.0, 1.3.1, 1.3.2, 1.3.3, 1.3.4, 1.3.5, 1.3.6 or 1.3.7";
        install(&root, "lovable-tagger", "1.2.0");
        assert_eq!(
            declined(),
            format!("lovable-tagger 1.2.0 installed, {want}")
        );
        install(&root, "lovable-tagger", "1.4.0");
        assert_eq!(
            declined(),
            format!("lovable-tagger 1.4.0 installed, {want}")
        );
        std::fs::remove_dir_all(root.join("node_modules/lovable-tagger")).unwrap();
        assert_eq!(declined(), format!("lovable-tagger not installed, {want}"));
        // Behind a guard that does not hold the import still loads.
        std::fs::write(
            &config,
            REACT_APP_CONFIG.replace("mode === \"development\"", "mode === \"production\""),
        )
        .unwrap();
        assert_eq!(declined(), format!("lovable-tagger not installed, {want}"));
        for version in LOVABLE_TAGGER {
            install(&root, "lovable-tagger", version);
            assert!(
                read_static(&root, &config, "serve", "development").is_ok(),
                "{version}"
            );
        }
        // No import: the package is not looked at.
        std::fs::remove_dir_all(root.join("node_modules/lovable-tagger")).unwrap();
        std::fs::write(
            &config,
            "import { defineConfig } from \"vite\";\nimport react from \"@vitejs/plugin-react\";\nexport default defineConfig({ plugins: [react()] });\n",
        )
        .unwrap();
        assert!(read_static(&root, &config, "serve", "development").is_ok());
    }

    /// A config that lists `tanstackStart()` is a Start app's: the plain
    /// reader hands it to the Start reader (which here finds no Start
    /// install), a Start plugin behind a false guard leaves a React app's
    /// config, and the Start plugins' options outside the shape, or the
    /// two plugins the Start reader knows listed without Start, decline.
    #[test]
    fn a_tanstack_start_config_is_the_start_readers() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        let read = |source: &str| {
            std::fs::write(&config, source).unwrap();
            read_static(&root, &config, "serve", "development")
        };
        let imports = "import { defineConfig } from \"vite\";\n\
                       import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
                       import react from \"@vitejs/plugin-react\";\n\
                       import tailwindcss from \"@tailwindcss/vite\";\n\
                       import tsConfigPaths from \"vite-tsconfig-paths\";\n";
        for plugins in [
            "tanstackStart(), react()",
            "tanstackStart({}), react()",
            "tanstackStart({ server: { entry: \"server\" } }), react()",
            "tanstackStart({ importProtection: { behavior: \"error\", client: { files: [\"**/server/**\"], specifiers: [\"server-only\"] } } }), react()",
            "tsConfigPaths(), tailwindcss(), tanstackStart(), react()",
            "tsConfigPaths({ projects: [\"./tsconfig.json\"] }), tanstackStart(), react()",
            "tsConfigPaths({ projects: [\"./tsconfig.app.json\", \"./packages/lib\"] }), tanstackStart(), react()",
        ] {
            assert_eq!(
                read(&format!(
                    "{imports}export default defineConfig({{ plugins: [{plugins}] }});\n"
                ))
                .err()
                .as_deref(),
                Some("@tanstack/react-start not installed"),
                "the Start reader's: [{plugins}]"
            );
        }
        // Behind a guard that does not hold, Start is not listed: a React
        // app's config, read here.
        let out = read(&format!(
            "{imports}export default defineConfig(({{ command }}) => ({{ plugins: [command === \"build\" && tanstackStart(), react()] }}));\n"
        ))
        .unwrap();
        assert_eq!(out["activePlugins"], 0);
        assert_eq!(out.get("startRouter"), None);
        for plugins in [
            "tanstackStart({ srcDirectory: \"app\" }), react()",
            "tanstackStart({ importProtection: { behavior: \"warn\" } }), react()",
            "tanstackStart({ importProtection: { behavior: { dev: \"error\" } } }), react()",
            "tanstackStart({ importProtection: { client: { files: [/server/] } } }), react()",
            "tanstackStart({ importProtection: { enabled: false } }), react()",
            "tanstackStart({ server: { entry: \"../server\" } }), react()",
            "tanstackStart(options), react()",
            "tanstackStart(), tanstackStart(), react()",
            "tsConfigPaths({ projects: [tsconfig] }), tanstackStart(), react()",
            "tsConfigPaths({ projects: [\"./tsconfig.json\"], loose: true }), tanstackStart(), react()",
            "tsConfigPaths({ root: \".\" }), tanstackStart(), react()",
            "tailwindcss({}), tanstackStart(), react()",
        ] {
            assert!(
                read(&format!(
                    "{imports}export default defineConfig({{ plugins: [{plugins}] }});\n"
                ))
                .err()
                .is_some_and(|r| r.starts_with("config is outside the literal shape")),
                "must decline: [{plugins}]"
            );
        }
        for plugins in ["tailwindcss(), react()", "tsConfigPaths(), react()"] {
            assert!(
                read(&format!(
                    "{imports}export default defineConfig({{ plugins: [{plugins}] }});\n"
                ))
                .err()
                .is_some_and(|r| r.starts_with(
                    "tailwindcss() or tsConfigPaths() is listed without tanstackStart()"
                )),
                "must decline: [{plugins}]"
            );
        }
        assert_eq!(
            read(&format!(
                "{imports}import stylex from \"@stylexjs/unplugin\";\nexport default defineConfig({{ plugins: [tanstackStart(), react()] }});\n"
            ))
            .err()
            .as_deref(),
            Some("@stylexjs/unplugin or lovable-tagger is imported beside tanstackStart() (the Start template is for neither)")
        );
        assert_eq!(
            read(&format!(
                "{imports}export default defineConfig({{ plugins: [tanstackStart()] }});\n"
            ))
            .err()
            .as_deref(),
            Some("react() is not listed in plugins")
        );
    }

    /// The nearest `node_modules/<name>` is the package Node loads: one with no
    /// readable version declines, a farther copy with one is not read instead.
    #[test]
    fn the_nearest_install_is_the_version_read() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        std::fs::write(&config, REACT_APP_CONFIG).unwrap();
        let nested = root.join("app");
        std::fs::create_dir_all(nested.join("node_modules/vite")).unwrap();
        std::fs::write(nested.join("node_modules/vite/package.json"), "{ broken").unwrap();
        std::fs::write(nested.join("package.json"), "{}").unwrap();
        let nested_config = nested.join("vite.config.ts");
        std::fs::write(&nested_config, REACT_APP_CONFIG).unwrap();
        assert_eq!(
            read_static(&nested, &nested_config, "serve", "development")
                .err()
                .as_deref(),
            Some("vite's package.json has no readable version")
        );
        assert_eq!(installed_version(&nested, "vite"), None);
        assert_eq!(installed_version(&root, "vite").as_deref(), Some("8.3.8"));
        assert_eq!(
            installed_version(&nested, "@vitejs/plugin-react").as_deref(),
            Some("6.0.5")
        );
    }

    /// A toolchain off the list, on the React app's config: declined by the version,
    /// before the shape is read.
    #[test]
    fn the_react_app_config_on_another_toolchain_goes_to_the_engine() {
        let (_dir, root) = react_root();
        let config = root.join("vite.config.ts");
        std::fs::write(&config, REACT_APP_CONFIG).unwrap();
        install(&root, "@vitejs/plugin-react", "6.2.0");
        assert_eq!(
            read_static(&root, &config, "serve", "development")
                .err()
                .as_deref(),
            Some("@vitejs/plugin-react 6.2.0 installed, the template is for 6.0.5 or 6.1.2")
        );
        install(&root, "@vitejs/plugin-react", "6.1.2");
        install(&root, "vite", "8.4.0");
        assert_eq!(
            read_static(&root, &config, "serve", "development")
                .err()
                .as_deref(),
            Some("vite 8.4.0 installed, the template is for 8.3.5 or 8.3.8")
        );
        install(&root, "vite", "8.3.5");
        assert!(read_static(&root, &config, "serve", "development").is_ok());
    }
}
