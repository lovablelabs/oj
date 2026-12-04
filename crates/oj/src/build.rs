// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context};
use html_tags::{PageRef, Tag};
use oj_server::plugins::PluginHost;
use oj_server::rolldown_runtime::on_rolldown;
use rolldown::{
    BundlerBuilder, BundlerOptions, InputItem, OutputFormat, RawMinifyOptions, SourceMapType,
};
use rolldown_plugin::__inner::{Pluginable, SharedPluginable};
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookRenderChunkArgs, HookRenderChunkOutput,
    HookRenderChunkReturn, HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn,
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, Plugin,
    PluginContext, SharedLoadPluginContext, SharedTransformPluginContext,
};

/// Both config loaders replace a function-valued rollup option with this marker
/// (the config is evaluated in a sandbox / a subprocess and travels as JSON, so
/// the function itself cannot reach the bundler). oj warns instead of silently
/// building without the option.
const FN_MARKER: &str = "__oj_fn__";

/// rolldown's batched diagnostics rendered the way Vite prints them (message,
/// file and frame), instead of a `Debug` dump.
macro_rules! rolldown_failure {
    ($($label:tt)*) => {
        |errs| {
            let detail = errs
                .into_vec()
                .iter()
                .map(|e| e.to_diagnostic().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::anyhow!("{}:\n{detail}", format!($($label)*))
        }
    };
}

fn warn_fn_option(key: &str, hint: &str) {
    build_warning(format!(
        "oj build: (!) build.rollupOptions.{key} is a function, which oj cannot run (the \
         config is serialized before the build); the option is ignored. {hint}"
    ));
}

/// A `(!)` config warning on stderr, as `vite build` prints its own. Unit
/// tests read back the ones their build printed (`take_build_warnings`): a
/// `#[tokio::test]` build reads its config on the test's own thread.
fn build_warning(msg: String) {
    eprintln!("{msg}");
    #[cfg(test)]
    BUILD_WARNINGS.with(|w| w.borrow_mut().push(msg));
}

#[cfg(test)]
thread_local! {
    static BUILD_WARNINGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The config warnings builds on this thread printed since the last call.
#[cfg(test)]
pub(crate) fn take_build_warnings() -> Vec<String> {
    BUILD_WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()))
}

/// Every closeBundle's gated-out RPC counts `[resolveId, load, transform]`
/// by app root: what `--debug hook-gate` prints, for the gate's tests.
#[cfg(test)]
static GATE_SKIPS: std::sync::Mutex<Vec<(PathBuf, [u64; 3])>> = std::sync::Mutex::new(Vec::new());

/// The gate counts of the builds of `root`, in closeBundle order.
#[cfg(test)]
pub(crate) fn gate_skips(root: &Path) -> Vec<[u64; 3]> {
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let root = canonical(root);
    GATE_SKIPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(r, _)| canonical(r) == root)
        .map(|(_, counts)| *counts)
        .collect()
}

fn is_fn_marker(v: &serde_json::Value) -> bool {
    v.as_str() == Some(FN_MARKER)
}

fn ro_output(ro: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
    let output = ro?.get("output")?;
    if output.is_array() {
        output.get(0)
    } else {
        Some(output)
    }
}

fn ro_output_str(ro: Option<&serde_json::Value>, key: &str) -> Option<String> {
    let v = ro_output(ro)?.get(key)?;
    if is_fn_marker(v) {
        warn_fn_option(
            &format!("output.{key}"),
            "Use a pattern string such as \"assets/[name]-[hash].js\".",
        );
        return None;
    }
    v.as_str().map(String::from)
}

/// `rollupOptions.external`: specifiers as strings and RegExps (a RegExp
/// literal arrives as `{ __oj_regex__ }`); a function cannot cross the
/// config's JSON boundary and is warned about.
/// Rollup's `preserveEntrySignatures` / an emitted chunk's
/// `preserveSignature` value as rolldown takes it.
fn preserve_entry_signatures_of(
    value: &serde_json::Value,
) -> Option<rolldown_common::PreserveEntrySignatures> {
    use rolldown_common::PreserveEntrySignatures as P;
    match value {
        serde_json::Value::Bool(false) => Some(P::False),
        serde_json::Value::String(s) => match s.as_str() {
            "strict" => Some(P::Strict),
            "allow-extension" => Some(P::AllowExtension),
            "exports-only" => Some(P::ExportsOnly),
            _ => None,
        },
        _ => None,
    }
}

fn ro_external(
    ro: Option<&serde_json::Value>,
) -> Vec<rolldown_utils::pattern_filter::StringOrRegex> {
    use rolldown_utils::pattern_filter::StringOrRegex;
    let one = |v: &serde_json::Value| -> Option<StringOrRegex> {
        match v {
            serde_json::Value::String(s) if s == FN_MARKER => {
                warn_fn_option(
                    "external",
                    "List the external specifiers as strings or RegExps.",
                );
                None
            }
            serde_json::Value::String(s) => Some(StringOrRegex::String(s.clone())),
            serde_json::Value::Object(_) => oj_config::js_regex_of(v)
                .and_then(|(src, flags)| {
                    rolldown_utils::js_regex::HybridRegex::with_flags(&src, &flags).ok()
                })
                .map(StringOrRegex::Regex),
            _ => None,
        }
    };
    match ro.and_then(|v| v.get("external")) {
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(one).collect(),
        Some(v) => one(v).into_iter().collect(),
        None => Vec::new(),
    }
}

/// The `rollupOptions.output` settings Vite spreads into rolldown's output
/// options and oj forwards for its (single) output: format, banner/footer/
/// intro/outro strings, globals and paths maps, umd/iife `name` and `extend`,
/// `inlineDynamicImports` / `codeSplitting: false`.
#[derive(Debug, Default, Clone)]
struct OutputOverrides {
    format: Option<OutputFormat>,
    banner: Option<String>,
    footer: Option<String>,
    intro: Option<String>,
    outro: Option<String>,
    globals: Option<std::collections::HashMap<String, String>>,
    paths: Option<std::collections::HashMap<String, String>>,
    name: Option<String>,
    extend: Option<bool>,
    inline_dynamic_imports: bool,
    /// `output.hashCharacters`: `base64` (rolldown's default), `base36`, `hex`.
    hash_characters: Option<rolldown_common::HashCharacters>,
    /// `output.exports`: `auto`, `named`, `default`, `none`.
    exports: Option<rolldown_common::OutputExports>,
    external_live_bindings: Option<bool>,
    keep_names: Option<bool>,
    /// `output.minify` as written (a boolean or an object), resolved against
    /// the build's own minify setting by [`ro_output_minify`].
    minify: Option<serde_json::Value>,
    /// `output.comments` as written (a boolean or an object), merged over
    /// Vite's defaults by [`vite_output_comments_with`].
    comments: Option<serde_json::Value>,
}

/// The `rollupOptions.output` keys oj reads (here, in the file-name and
/// chunking code, or the sourcemap options) or Vite rejects itself; any
/// other is dropped, with a warning naming it.
const OUTPUT_KEYS_READ: &[&str] = &[
    "advancedChunks",
    "assetFileNames",
    "banner",
    "chunkFileNames",
    "codeSplitting",
    "comments",
    "dir",
    "entryFileNames",
    "exports",
    "extend",
    "externalLiveBindings",
    "file",
    "footer",
    "format",
    "globals",
    "hashCharacters",
    "inlineDynamicImports",
    "intro",
    "keepNames",
    "manualChunks",
    "minify",
    "name",
    "outro",
    "paths",
    "plugins",
    "sourcemap",
    "sourcemapBaseUrl",
    "sourcemapDebugIds",
    "sourcemapExcludeSources",
    "sourcemapIgnoreList",
    "sourcemapPathTransform",
];

fn ro_output_overrides(ro: Option<&serde_json::Value>) -> OutputOverrides {
    let mut ov = OutputOverrides::default();
    if let Some(arr) = ro.and_then(|r| r.get("output")).and_then(|o| o.as_array()) {
        if arr.len() > 1 {
            build_warning(format!(
                "oj build: (!) build.rollupOptions.output lists {} outputs; oj builds the first one only.",
                arr.len()
            ));
        }
    }
    let Some(out) = ro_output(ro) else { return ov };
    if out.get("file").is_some_and(|v| !v.is_null()) {
        eprintln!(
            "oj build: (!) build.rollupOptions.output.file is not supported (Vite rejects it too);              use build.outDir and output.entryFileNames."
        );
    }
    if out.get("sourcemap").is_some_and(|v| !v.is_null()) {
        eprintln!("oj build: (!) build.rollupOptions.output.sourcemap is ignored; use build.sourcemap instead (as in Vite).");
    }
    if out.get("plugins").is_some_and(|v| !v.is_null()) {
        eprintln!("oj build: (!) build.rollupOptions.output.plugins is not supported; output plugins are ignored.");
    }
    ov.format = match out.get("format").and_then(|v| v.as_str()) {
        None | Some("es") | Some("esm") | Some("module") => None,
        Some("cjs") | Some("commonjs") => Some(OutputFormat::Cjs),
        Some("umd") => Some(OutputFormat::Umd),
        Some("iife") => Some(OutputFormat::Iife),
        Some(other) => {
            eprintln!("oj build: (!) build.rollupOptions.output.format \"{other}\" is not supported; building es.");
            None
        }
    };
    let addon = |key: &str| -> Option<String> {
        let v = out.get(key)?;
        if is_fn_marker(v) {
            warn_fn_option(&format!("output.{key}"), "Use a string.");
            return None;
        }
        v.as_str().map(String::from)
    };
    ov.banner = addon("banner");
    ov.footer = addon("footer");
    ov.intro = addon("intro");
    ov.outro = addon("outro");
    let str_map = |key: &str| -> Option<std::collections::HashMap<String, String>> {
        let v = out.get(key)?;
        if is_fn_marker(v) {
            warn_fn_option(
                &format!("output.{key}"),
                "Use an object of specifier -> value.",
            );
            return None;
        }
        let obj = v.as_object()?;
        Some(
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect(),
        )
    };
    ov.globals = str_map("globals");
    ov.paths = str_map("paths");
    ov.name = out.get("name").and_then(|v| v.as_str()).map(String::from);
    ov.extend = out.get("extend").and_then(|v| v.as_bool());
    ov.inline_dynamic_imports = out.get("inlineDynamicImports").and_then(|v| v.as_bool())
        == Some(true)
        || out.get("codeSplitting").and_then(|v| v.as_bool()) == Some(false)
        || matches!(
            ov.format,
            Some(OutputFormat::Umd) | Some(OutputFormat::Iife)
        );
    ov.hash_characters = match out.get("hashCharacters").and_then(|v| v.as_str()) {
        Some("hex") => Some(rolldown_common::HashCharacters::Hex),
        Some("base36") => Some(rolldown_common::HashCharacters::Base36),
        Some("base64") => Some(rolldown_common::HashCharacters::Base64),
        Some(other) => {
            build_warning(format!(
                "oj build: (!) build.rollupOptions.output.hashCharacters \"{other}\" is not one of base64, base36, hex; the option is ignored."
            ));
            None
        }
        None => None,
    };
    ov.exports = match out.get("exports").and_then(|v| v.as_str()) {
        Some("auto") => Some(rolldown_common::OutputExports::Auto),
        Some("named") => Some(rolldown_common::OutputExports::Named),
        Some("default") => Some(rolldown_common::OutputExports::Default),
        Some("none") => Some(rolldown_common::OutputExports::None),
        _ => None,
    };
    ov.external_live_bindings = out.get("externalLiveBindings").and_then(|v| v.as_bool());
    ov.keep_names = out.get("keepNames").and_then(|v| v.as_bool());
    ov.minify = out
        .get("minify")
        .filter(|v| v.is_boolean() || v.is_object() || v.as_str() == Some("dce-only"))
        .cloned();
    ov.comments = out
        .get("comments")
        .filter(|v| v.is_boolean() || v.is_object())
        .cloned();
    if let Some(obj) = out.as_object() {
        for key in obj
            .keys()
            .filter(|k| !OUTPUT_KEYS_READ.contains(&k.as_str()))
        {
            build_warning(format!(
                "oj build: (!) build.rollupOptions.output.{key} is not supported by oj; the option is ignored."
            ));
        }
    }
    ov
}

/// `output.minify` over the build's own setting, as Vite resolves it
/// (build.ts): unset keeps the build's; a boolean or `'dce-only'` replaces
/// it; an object merges over the build's when that is an object (the ES
/// library's `{ compress, mangle, codegen: false }`), else replaces it, and
/// is read as rolldown's binding reads a minify object (see
/// [`minify_object`]).
fn ro_output_minify(
    value: Option<&serde_json::Value>,
    resolved: RawMinifyOptions,
) -> RawMinifyOptions {
    match value {
        None => resolved,
        Some(serde_json::Value::Bool(b)) => RawMinifyOptions::Bool(*b),
        Some(serde_json::Value::String(s)) if s == "dce-only" => {
            RawMinifyOptions::DeadCodeEliminationOnly
        }
        Some(serde_json::Value::Object(o)) => {
            let mut merged = serde_json::Map::new();
            if let RawMinifyOptions::Object(base) = resolved {
                merged.insert("mangle".into(), base.mangle.is_some().into());
                merged.insert("compress".into(), base.compress.is_some().into());
                merged.insert("codegen".into(), base.remove_whitespace.into());
            }
            merged.extend(o.iter().map(|(k, v)| (k.clone(), v.clone())));
            RawMinifyOptions::Object(minify_object(&merged))
        }
        Some(_) => resolved,
    }
}

/// A minify object as rolldown's binding reads one: `mangle` and
/// `compress` off only under `false`, each a boolean or its own options
/// (`toplevel`, `keepNames`, `reserved`; `target`, `dropConsole`,
/// `dropDebugger`, `joinVars`, `sequences`, `unused`, `keepNames`,
/// `dropLabels`, `maxIterations`), `codegen: false` or
/// `codegen.removeWhitespace: false` keeping the whitespace and
/// `codegen.asciiOnly` escaping the output. `compress.treeshake` and
/// `mangleProps` are not supported and warned about.
fn minify_object(
    o: &serde_json::Map<String, serde_json::Value>,
) -> rolldown_common::RawMinifyOptionsDetailed {
    use serde_json::Value;
    let keep_names_of = |k: &Value| -> (bool, bool) {
        match k {
            Value::Bool(b) => (*b, *b),
            Value::Object(k) => (
                k.get("function").and_then(Value::as_bool).unwrap_or(false),
                k.get("class").and_then(Value::as_bool).unwrap_or(false),
            ),
            _ => (false, false),
        }
    };
    fn strings(v: Option<&Value>) -> Option<Vec<&str>> {
        v.and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).collect())
    }
    if o.contains_key("mangleProps") {
        build_warning(
            "oj build: (!) build.rollupOptions.output.minify.mangleProps is not supported by oj; the option is ignored."
                .to_string(),
        );
    }
    let mangle = match o.get("mangle") {
        Some(Value::Bool(false)) => None,
        Some(Value::Object(m)) => Some(rolldown_common::RawMangleOptions {
            top_level: m.get("toplevel").and_then(Value::as_bool),
            keep_names: m.get("keepNames").map(|k| {
                let (function, class) = keep_names_of(k);
                oxc_minifier::MangleOptionsKeepNames { function, class }
            }),
            reserved: strings(m.get("reserved"))
                .map(|names| names.into_iter().map(Into::into).collect()),
        }),
        _ => Some(rolldown_common::RawMangleOptions::default()),
    };
    let compress = match o.get("compress") {
        Some(Value::Bool(false)) => None,
        Some(Value::Object(c)) => {
            if c.contains_key("treeshake") {
                build_warning(
                    "oj build: (!) build.rollupOptions.output.minify.compress.treeshake is not supported by oj; the option is ignored."
                        .to_string(),
                );
            }
            let target = match c.get("target") {
                Some(Value::String(s)) => Some(oxc_transformer::EngineTargets::from_target(s)),
                Some(Value::Array(_)) => strings(c.get("target"))
                    .map(|list| oxc_transformer::EngineTargets::from_target_list(&list)),
                _ => None,
            };
            let target = match target {
                Some(Ok(t)) => Some(t),
                Some(Err(e)) => {
                    build_warning(format!(
                        "oj build: (!) build.rollupOptions.output.minify.compress.target: {e}; the option is ignored."
                    ));
                    None
                }
                None => None,
            };
            Some(rolldown_common::RawCompressOptions {
                target,
                drop_console: c.get("dropConsole").and_then(Value::as_bool),
                drop_debugger: c.get("dropDebugger").and_then(Value::as_bool),
                join_vars: c.get("joinVars").and_then(Value::as_bool),
                sequences: c.get("sequences").and_then(Value::as_bool),
                unused: c.get("unused").and_then(|u| match u {
                    Value::Bool(true) => Some(oxc_minifier::CompressOptionsUnused::Remove),
                    Value::Bool(false) => Some(oxc_minifier::CompressOptionsUnused::Keep),
                    Value::String(s) if s == "keep_assign" => {
                        Some(oxc_minifier::CompressOptionsUnused::KeepAssign)
                    }
                    _ => None,
                }),
                keep_names: c.get("keepNames").map(|k| {
                    let (function, class) = keep_names_of(k);
                    oxc_minifier::CompressOptionsKeepNames { function, class }
                }),
                treeshake: None,
                drop_labels: strings(c.get("dropLabels"))
                    .map(|labels| labels.into_iter().map(str::to_string).collect()),
                max_iterations: c
                    .get("maxIterations")
                    .and_then(Value::as_u64)
                    .and_then(|n| u8::try_from(n).ok()),
            })
        }
        _ => Some(rolldown_common::RawCompressOptions::default()),
    };
    let codegen = o.get("codegen");
    rolldown_common::RawMinifyOptionsDetailed {
        mangle,
        mangle_properties: None,
        compress,
        remove_whitespace: match codegen {
            Some(Value::Bool(b)) => *b,
            Some(Value::Object(c)) => c
                .get("removeWhitespace")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            _ => true,
        },
        ascii_only: match codegen {
            Some(Value::Object(c)) => c.get("asciiOnly").and_then(Value::as_bool).unwrap_or(false),
            _ => false,
        },
    }
}

/// [`vite_output_comments`] with the config's `output.comments` applied as
/// Vite does (build.ts): a boolean stands for all three, an object's keys
/// override Vite's defaults.
pub(crate) fn vite_output_comments_with(
    minify: bool,
    es_lib: bool,
    value: Option<&serde_json::Value>,
) -> rolldown_common::CommentsOptions {
    let mut comments = vite_output_comments(minify, es_lib);
    match value {
        Some(serde_json::Value::Bool(b)) => {
            comments = rolldown_common::CommentsOptions {
                legal: *b,
                annotation: *b,
                jsdoc: *b,
            };
        }
        Some(serde_json::Value::Object(o)) => {
            if let Some(b) = o.get("legal").and_then(|v| v.as_bool()) {
                comments.legal = b;
            }
            if let Some(b) = o.get("annotation").and_then(|v| v.as_bool()) {
                comments.annotation = b;
            }
            if let Some(b) = o.get("jsdoc").and_then(|v| v.as_bool()) {
                comments.jsdoc = b;
            }
        }
        _ => {}
    }
    comments
}

/// The `rollupOptions.output.sourcemap*` settings rolldown takes, as Vite
/// spreads them into its output options: `sourcemapIgnoreList` (rolldown's
/// JS side defaults it to `/node_modules/`: bindingify-output-options.ts
/// `sourcemapIgnoreList ?? /node_modules/`), `sourcemapDebugIds`,
/// `sourcemapBaseUrl` and `sourcemapExcludeSources`. A function
/// (`sourcemapIgnoreList`, `sourcemapPathTransform`) cannot cross the config's
/// JSON boundary and is warned about.
#[derive(Debug, Default)]
struct SourcemapOverrides {
    ignore_list: Option<rolldown_common::SourceMapIgnoreList>,
    debug_ids: Option<bool>,
    base_url: Option<String>,
    exclude_sources: Option<bool>,
}

fn ro_sourcemap_options(ro: Option<&serde_json::Value>) -> SourcemapOverrides {
    use rolldown_common::SourceMapIgnoreList;
    use rolldown_utils::pattern_filter::StringOrRegex;
    let out = ro_output(ro);
    let get = |key: &str| out.and_then(|o| o.get(key)).filter(|v| !v.is_null());
    let default_ignore = || {
        rolldown_utils::js_regex::HybridRegex::new("node_modules")
            .ok()
            .map(|re| SourceMapIgnoreList::StringOrRegex(StringOrRegex::Regex(re)))
    };
    let ignore_list = match get("sourcemapIgnoreList") {
        None => default_ignore(),
        Some(serde_json::Value::Bool(b)) => Some(SourceMapIgnoreList::Boolean(*b)),
        Some(v) if is_fn_marker(v) => {
            warn_fn_option(
                "output.sourcemapIgnoreList",
                "Use a boolean or a RegExp; the default (/node_modules/) applies.",
            );
            default_ignore()
        }
        Some(serde_json::Value::String(s)) => Some(SourceMapIgnoreList::StringOrRegex(
            StringOrRegex::String(s.clone()),
        )),
        Some(v @ serde_json::Value::Object(_)) => oj_config::js_regex_of(v)
            .and_then(|(src, flags)| {
                rolldown_utils::js_regex::HybridRegex::with_flags(&src, &flags).ok()
            })
            .map(|re| SourceMapIgnoreList::StringOrRegex(StringOrRegex::Regex(re)))
            .or_else(default_ignore),
        Some(_) => default_ignore(),
    };
    if get("sourcemapPathTransform").is_some_and(is_fn_marker) {
        warn_fn_option(
            "output.sourcemapPathTransform",
            "The maps keep rolldown's source paths.",
        );
    }
    let string = |key: &str| -> Option<String> {
        let v = get(key)?;
        if is_fn_marker(v) {
            warn_fn_option(&format!("output.{key}"), "Use a string.");
            return None;
        }
        v.as_str().map(String::from)
    };
    SourcemapOverrides {
        ignore_list,
        debug_ids: get("sourcemapDebugIds").and_then(|v| v.as_bool()),
        base_url: string("sourcemapBaseUrl"),
        exclude_sources: get("sourcemapExcludeSources").and_then(|v| v.as_bool()),
    }
}

/// `rollupOptions.treeshake`: `false` turns rolldown's tree shaking off; an
/// object forwards `moduleSideEffects` (a boolean; a rule list or function
/// is warned about), `annotations`, `unknownGlobalSideEffects` and
/// `commonjs`.
fn ro_treeshake(ro: Option<&serde_json::Value>) -> rolldown_common::TreeshakeOptions {
    match ro.and_then(|r| r.get("treeshake")) {
        Some(serde_json::Value::Bool(false)) => rolldown_common::TreeshakeOptions::Boolean(false),
        Some(serde_json::Value::Object(o)) => {
            let mut inner = rolldown_common::InnerOptions::default();
            match o.get("moduleSideEffects") {
                None => {}
                Some(serde_json::Value::Bool(b)) => {
                    inner.module_side_effects = rolldown_common::ModuleSideEffects::Boolean(*b);
                }
                Some(v) if is_fn_marker(v) => warn_fn_option(
                    "treeshake.moduleSideEffects",
                    "Use a boolean.",
                ),
                Some(_) => build_warning(
                    "oj build: (!) build.rollupOptions.treeshake.moduleSideEffects takes a boolean in oj; the option is ignored."
                        .to_string(),
                ),
            }
            if let Some(b) = o.get("annotations").and_then(|v| v.as_bool()) {
                inner.annotations = Some(b);
            }
            if let Some(b) = o.get("unknownGlobalSideEffects").and_then(|v| v.as_bool()) {
                inner.unknown_global_side_effects = Some(b);
            }
            if let Some(b) = o.get("commonjs").and_then(|v| v.as_bool()) {
                inner.commonjs = Some(b);
            }
            rolldown_common::TreeshakeOptions::Option(inner)
        }
        _ => rolldown_common::TreeshakeOptions::default(),
    }
}

fn addon_option(s: Option<String>) -> Option<rolldown_common::AddonOutputOption> {
    s.map(|s| rolldown_common::AddonOutputOption::String(Some(s)))
}

/// The sheets a build compiled, by module path in load order, shared by the
/// plugin that compiles them and the build that writes them. Each sheet is
/// behind an `Arc`: a chunk's render reads the whole set.
type CollectedCss = Arc<Mutex<Vec<(Arc<str>, Arc<str>)>>>;

#[derive(Debug)]
struct OjCssPlugin {
    collected: CollectedCss,
    root: PathBuf,
    /// `virtual:oj-routes`' id: `oj-routes.tsx` under the root.
    routes_id: String,
    has_postcss: bool,
    client: bool,
    inline_limit: u64,
    // The user plugin host, so CSS sources pass through the plugin `transform`
    // chain (e.g. UnoCSS's directive transformer resolving `@apply`) before oj
    // preprocesses/compiles them, matching Vite where CSS is a real module.
    host: Option<Arc<PluginHost>>,
    css_transform_enabled: Arc<tokio::sync::OnceCell<bool>>,
    /// The config's `css` block alone (`preprocessorOptions`: Sass
    /// additionalData/loadPaths, Less/Stylus options, applied the same way
    /// the dev server applies them; `modules`; `transformer`), as a config
    /// `oj_config`'s css helpers read it off.
    css: Arc<oj_config::OjConfig>,
    /// The `json` block (`namedExports`, `stringify`) for the JSON modules.
    json: oj_config::JsonOptions,
    /// The resolver an `import.meta.glob` pattern's static prefix maps
    /// through tsconfig `paths` with (`resolve.tsconfigPaths`); None when
    /// the config has no native `paths` mapping.
    glob_paths: Option<GlobPathsResolver>,
    /// `resolve.alias`, root and public dir for specifiers inside stylesheets.
    resolve: oj_css::CssResolveConfig,
    /// Inline `<script type="module">` bodies keyed by their html-proxy id.
    html_inline: Arc<Mutex<std::collections::HashMap<String, String>>>,
    /// What a `?worker&inline` bundle inherits from the app build (Vite's
    /// `bundleWorkerEntry` builds the worker under the app's resolved config).
    /// None: a bare browser bundle (server and library builds).
    worker: Option<Arc<WorkerBundleOpts>>,
    /// Vite's resolved `build.cssMinify` (defaults to `build.minify`).
    /// `?worker` entries already bundled (Vite's bundleWorkerEntry cache), by
    /// entry and the chain of workers above it: what the bundle produced and
    /// the emitted entry's file reference, so every import of one worker
    /// shares one bundle.
    worker_bundles: WorkerBundles,
    /// The worker entries this bundle is nested under, outermost first.
    worker_chain: Arc<Vec<String>>,
    /// The normalized `base` a public-file import's URL is built on.
    base: String,
    /// How this bundle writes an output file's URL into a chunk: under the
    /// base, or as `experimental.renderBuiltUrl` answers (see
    /// [`BuiltUrls`]).
    urls: Arc<BuiltUrls>,
    /// Each HTML page input (its absolute path) to the module it loads as:
    /// Vite's html proxy, importing the modulepreload polyfill and then the
    /// page's module scripts in order.
    pages: Arc<std::collections::HashMap<String, String>>,
    /// Where split chunk stylesheets go and how they are named, so a chunk's
    /// hash covers its stylesheet's name (vite:css-post's augmentChunkHash);
    /// None for builds that emit no split CSS.
    chunk_css_hashing: Option<(PathBuf, String)>,
    /// Where a `?url` stylesheet is written and how it is named: finished
    /// like a chunk's stylesheet (vite:css-post's renderChunk), so it is the
    /// same file as a linked copy of the same sheet. None: emitted as compiled.
    url_sheets: Option<(PathBuf, String)>,
    /// The names the build's sheets go by, by content (see
    /// [`SheetRegistry`]); None for a bundle that emits no split CSS.
    sheet_registry: Option<SharedSheetRegistry>,
    /// vite:asset's fileUrlMetadata: the postfix (`?v=1#x`) an asset import
    /// carries, by the url id its `import.meta.ROLLDOWN_FILE_URL_<ref>_<id>`
    /// names, appended to the URL when the reference resolves.
    url_postfixes: UrlPostfixes,
    /// vite:asset's importedAssetsFromFileUrl: each file URL reference as it
    /// resolved, (chunk preliminary file name, asset file), in order: the
    /// chunks' `importedAssets` (the manifest's `assets`).
    file_url_assets: FileUrlAssets,
    /// The emitted-chunk registry the user plugins' hooks share.
    emit: Option<Arc<EmitState>>,
    /// Where the chunks' sheets are recorded for the bundle hooks (see
    /// [`PlainChunkSheet`]); None where no hook could read them.
    sheets_record: Option<SheetRecord>,
    /// Each chunk's rendered sheet by the chunk's preliminary file name (see
    /// `rendered_sheet`): augmentChunkHash and renderChunk ask for the same
    /// one.
    rendered: Mutex<std::collections::HashMap<String, Option<Arc<ChunkStylesheet>>>>,
}

/// `virtual:oj-routes`' module id under `root`.
fn routes_module_id(root: &Path) -> String {
    root.join("oj-routes.tsx").to_string_lossy().into_owned()
}

/// A config of the `css` block alone, as `oj_config`'s css helpers read the
/// block off a whole config.
fn css_only_config(css: Option<oj_config::CssConfig>) -> oj_config::OjConfig {
    oj_config::OjConfig {
        css,
        ..Default::default()
    }
}

/// The app build settings an inline worker bundle shares with its importer:
/// alias/conditions (`rolldown_resolve`), target and JSX (`transform_options`),
/// the client `define` map and minification.
#[derive(Debug)]
struct WorkerBundleOpts {
    config: oj_config::OjConfig,
    is_production: bool,
    define: Vec<(String, String)>,
    /// The client's `build.minify`, as Vite's bundleWorkerEntry reads it.
    minifier: oj_config::Minifier,
    assets_dir: String,
    sourcemap: Option<SourceMapType>,
    /// The app's plugin host, where each worker bundle opens its container
    /// over `worker.plugins` (nested workers too).
    host: Option<Arc<PluginHost>>,
    /// vite:oxc's filters as the host resolved them, for the worker's own
    /// vite:oxc slot (Vite bundles a worker with the full plugin set).
    oxc_filters: Option<serde_json::Value>,
}

/// What a worker's own bundle produced (Vite's `bundleWorkerEntry` result):
/// the entry chunk's name and code, and every other output file (its other
/// chunks, their maps under `build.sourcemap` `true`/`hidden`, its assets),
/// which the importing bundle writes once it knows the worker is live
/// (worker.ts generateBundle; see [`OjCssPlugin::generate_bundle`]).
#[derive(Debug)]
struct WorkerBuilt {
    entry_file: String,
    entry_code: String,
    files: Vec<(String, rolldown_common::StrOrBytes)>,
    /// Every chunk of the bundle as Vite's worker cache records it (its
    /// `chunkManifests`), the entry first: the manifest's `_worker_` rows.
    chunks: Vec<WorkerChunkRow>,
}

/// One chunk of a worker's bundle for the manifest (Vite's
/// `getChunkManifest`): keyed `_worker_<file>`, with the chunk's original
/// file name as `src` (its facade module, root-relative; a chunk without
/// one has no `src`), its imports within the bundle and the assets its
/// modules emitted. The sheets a worker's modules import are not tracked
/// here: the nested bundle writes them as rolldown assets, with no record of
/// the chunk they belong to, so a row carries no `css`.
#[derive(Debug, Clone)]
struct WorkerChunkRow {
    file: String,
    name: String,
    src: Option<String>,
    is_entry: bool,
    is_dynamic_entry: bool,
    imports: Vec<String>,
    dynamic_imports: Vec<String>,
    assets: Vec<String>,
}

/// A `?worker` import's bundle as the importing bundle holds it: the output,
/// and the entry chunk's file reference where the entry is a file of its own
/// (None for `?worker&inline`, whose entry travels inside the importer).
#[derive(Debug)]
struct WorkerOutcome {
    built: Arc<WorkerBuilt>,
    reference: Option<String>,
}

/// A worker bundle's key: the entry (with `\0inline` for an inline bundle)
/// and the chain of workers the importing bundle is nested under.
type WorkerKey = (String, Arc<Vec<String>>);

/// One worker bundle as the importing bundle tracks it: the bundle, made
/// once, and the modules that imported it (Vite's `recordWorkerReference`:
/// the `?worker` module, or the module of a `new Worker(new URL(...))`).
/// Its files reach the output only while one of them is in a chunk (see
/// [`OjCssPlugin::generate_bundle`]).
#[derive(Debug, Default)]
struct WorkerSlot {
    bundle: Arc<tokio::sync::OnceCell<Arc<WorkerOutcome>>>,
    referencing: Vec<String>,
    /// The slot's place among the build's worker bundles, by first import:
    /// the order the manifest lists their rows in (Vite's cache keeps its
    /// bundles in insertion order).
    order: usize,
}

/// A worker bundle's container over `worker.plugins`, closed once the bundle
/// is done, or in the background when the load is dropped first.
struct WorkerContainer(Option<Arc<PluginHost>>);

impl WorkerContainer {
    async fn open(opts: Option<&Arc<WorkerBundleOpts>>, chain: &[String]) -> anyhow::Result<Self> {
        let Some(host) = opts.and_then(|o| o.host.as_ref()) else {
            return Ok(Self(None));
        };
        let container = host
            .open_worker_container(chain)
            .await
            .map_err(|e| anyhow::anyhow!("the worker plugin container: {e}"))?;
        Ok(Self(Some(Arc::new(container))))
    }

    fn host(&self) -> Option<Arc<PluginHost>> {
        self.0.clone()
    }

    async fn close(mut self) {
        if let Some(c) = self.0.take() {
            let _ = c.close_container().await;
        }
    }
}

impl Drop for WorkerContainer {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = c.close_container().await;
                });
            }
        }
    }
}

/// In-flight and finished `?worker` bundles by (entry, worker chain). Keyed by
/// the chain too, so two workers importing each other fail on the cycle instead
/// of waiting on each other's bundle.
type WorkerBundles = Arc<Mutex<std::collections::HashMap<WorkerKey, WorkerSlot>>>;

/// What `@import`/`@use`/`url()` specifiers inside stylesheets resolve through,
/// as Vite's CSS resolvers do: the environment's `resolve.alias` and
/// `resolve.dedupe`, the root and the public directory.
fn css_resolve_of(
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
    production: bool,
) -> oj_css::CssResolveConfig {
    oj_css::CssResolveConfig {
        root: root.to_path_buf(),
        public_dir: oj_config::public_dir(config, root).unwrap_or_default(),
        alias: oj_config::resolve_alias(config, env),
        dedupe: oj_config::environment_dedupe(config, env),
        // The environment's own `build.cssTarget` and `build.cssMinify`
        // (`environments.<name>.build`), else the top level's.
        targets: oj_config::environment_css_targets(config, env),
        minify: oj_config::environment_css_minify(config, env, env == "ssr"),
        production,
        modules: oj_server::css_modules_options(config),
        lightning: oj_server::css_lightning_options(config),
    }
}

fn assets_inline_limit_of(config: &oj_config::OjConfig) -> u64 {
    config
        .build
        .as_ref()
        .and_then(|b| b.assets_inline_limit)
        .unwrap_or(4096)
}

/// Vite's `build.cssCodeSplit` of the `env` environment (its own, else the
/// top level's) defaults to true: each chunk gets its own CSS.
fn css_code_split_of(config: &oj_config::OjConfig, env: &str) -> bool {
    oj_config::environment_css_code_split(config, env)
}

fn re_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '/' => out.push_str(r"[\\/]"),
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Chunking from `output.codeSplitting` (rolldown's current name for its
/// groups form; `advancedChunks` is the earlier spelling; either wins when
/// present) or the Rollup `output.manualChunks` object. A manualChunks value is a
/// module id: a bare package name matches that package under `node_modules`, a
/// `./`-relative or absolute path matches that source file (Rollup semantics).
/// The function forms cannot cross the JSON boundary and produce a warning.
fn manual_chunks(
    ro: Option<&serde_json::Value>,
    root: &Path,
) -> Option<rolldown_common::CodeSplittingMode> {
    let output = ro_output(ro)?;
    for key in ["codeSplitting", "advancedChunks"] {
        if let Some(mode) = output.get(key).and_then(advanced_chunks) {
            return Some(mode);
        }
    }
    let mc = output.get("manualChunks")?;
    if is_fn_marker(mc) {
        warn_fn_option(
            "output.manualChunks",
            "Use the object form ({ vendor: [\"react\"] }) or rolldown's output.codeSplitting groups.",
        );
        return None;
    }
    let map = mc.as_object()?;
    let mut groups = Vec::new();
    let mut priority = map.len() as u32;
    for (name, tokens) in map {
        let Some(arr) = tokens.as_array() else {
            continue;
        };
        let mut packages: Vec<String> = Vec::new();
        let mut paths: Vec<String> = Vec::new();
        for t in arr.iter().filter_map(|t| t.as_str()) {
            if t.starts_with("./") || t.starts_with("../") || Path::new(t).is_absolute() {
                let abs = if Path::new(t).is_absolute() {
                    PathBuf::from(t)
                } else {
                    root.join(t)
                };
                let abs = abs.canonicalize().unwrap_or(abs);
                paths.push(re_escape(&abs.to_string_lossy()));
            } else {
                packages.push(re_escape(t));
            }
        }
        let mut alts: Vec<String> = Vec::new();
        if !packages.is_empty() {
            alts.push(format!(
                r"[\\/]node_modules[\\/]({})([\\/]|$)",
                packages.join("|")
            ));
        }
        if !paths.is_empty() {
            alts.push(format!("^({})$", paths.join("|")));
        }
        if alts.is_empty() {
            continue;
        }
        let pattern = alts.join("|");
        let Ok(test) = rolldown_utils::js_regex::HybridRegex::new(&pattern) else {
            continue;
        };
        groups.push(rolldown_common::MatchGroup {
            name: rolldown_common::MatchGroupName::Static(name.clone()),
            test: Some(rolldown_common::MatchGroupTest::Regex(test)),
            priority: Some(priority),
            ..Default::default()
        });
        priority = priority.saturating_sub(1);
    }
    if groups.is_empty() {
        return None;
    }
    Some(rolldown_common::CodeSplittingMode::Advanced(
        rolldown_common::ManualCodeSplittingOptions {
            groups: Some(groups),
            ..Default::default()
        },
    ))
}

/// rolldown `output.codeSplitting` (or `advancedChunks`) groups from their JSON form. A group `test` is a
/// regex source (a RegExp literal arrives as `{ __oj_regex__ }`, a string is
/// taken as a regex like rolldown's own deserializer does); function tests and
/// names are warned about and skipped.
fn advanced_chunks(adv: &serde_json::Value) -> Option<rolldown_common::CodeSplittingMode> {
    let obj = adv.as_object()?;
    let f64_of = |k: &str| obj.get(k).and_then(|v| v.as_f64());
    let u32_of = |k: &str| obj.get(k).and_then(|v| v.as_u64()).map(|n| n as u32);
    let mut groups = Vec::new();
    for g in obj
        .get("groups")
        .and_then(|g| g.as_array())
        .into_iter()
        .flatten()
    {
        let Some(g) = g.as_object() else { continue };
        let name = match g.get("name") {
            Some(serde_json::Value::String(s)) if s == FN_MARKER => {
                warn_fn_option("output.codeSplitting.groups[].name", "Use a static name.");
                continue;
            }
            Some(serde_json::Value::String(s)) => s.clone(),
            _ => continue,
        };
        let test = match g.get("test") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if s == FN_MARKER => {
                warn_fn_option(
                    "output.codeSplitting.groups[].test",
                    "Use a RegExp or string.",
                );
                continue;
            }
            Some(serde_json::Value::String(s)) => Some((s.clone(), String::new())),
            Some(v @ serde_json::Value::Object(_)) => oj_config::js_regex_of(v),
            _ => None,
        };
        let test = match test {
            Some((src, flags)) => {
                match rolldown_utils::js_regex::HybridRegex::with_flags(&src, &flags) {
                    Ok(re) => Some(rolldown_common::MatchGroupTest::Regex(re)),
                    Err(_) => {
                        eprintln!("oj build: (!) codeSplitting group {name}: invalid test regex {src:?}; skipped");
                        continue;
                    }
                }
            }
            None => None,
        };
        let gf = |k: &str| g.get(k).and_then(|v| v.as_f64());
        let gu = |k: &str| g.get(k).and_then(|v| v.as_u64()).map(|n| n as u32);
        groups.push(rolldown_common::MatchGroup {
            name: rolldown_common::MatchGroupName::Static(name),
            test,
            priority: gu("priority"),
            min_size: gf("minSize"),
            max_size: gf("maxSize"),
            min_share_count: gu("minShareCount"),
            min_module_size: gf("minModuleSize"),
            max_module_size: gf("maxModuleSize"),
            tags: g.get("tags").and_then(|v| v.as_array()).map(|tags| {
                tags.iter()
                    .filter_map(|tag| tag.as_str())
                    .map(|tag| rolldown_common::ModuleTag::from(tag.to_string()))
                    .collect()
            }),
            include_dependencies_recursively: g
                .get("includeDependenciesRecursively")
                .and_then(|v| v.as_bool()),
            ..Default::default()
        });
    }
    if groups.is_empty() {
        return None;
    }
    Some(rolldown_common::CodeSplittingMode::Advanced(
        rolldown_common::ManualCodeSplittingOptions {
            groups: Some(groups),
            min_share_count: u32_of("minShareCount"),
            min_size: f64_of("minSize"),
            max_size: f64_of("maxSize"),
            min_module_size: f64_of("minModuleSize"),
            max_module_size: f64_of("maxModuleSize"),
            include_dependencies_recursively: obj
                .get("includeDependenciesRecursively")
                .and_then(|v| v.as_bool()),
            ..Default::default()
        },
    ))
}

/// rolldown's oxc transform settings: `build.target`, and the JSX runtime /
/// importSource / pragmas from `oxc.jsx` or `esbuild.jsx*` (what plugin-react's
/// `jsxImportSource` becomes). `development` follows NODE_ENV as in Vite, so a
/// development-mode build uses `jsx-dev-runtime`.
fn transform_options(
    config: &oj_config::OjConfig,
    is_production: bool,
    env: &str,
) -> Option<rolldown_common::BundlerTransformOptions> {
    let jsx = oj_config::jsx_settings(config);
    let classic = jsx.runtime.as_deref() == Some("classic");
    Some(rolldown_common::BundlerTransformOptions {
        // The `env` environment's `build.target` (its own, else the top
        // level's); `false` hands rolldown no target (build.ts), so nothing
        // is lowered.
        target: oj_config::environment_build_targets_opt(config, env)
            .map(rolldown_common::Either::Right),
        // `runtime` stays None unless configured: rolldown only merges the
        // tsconfig `compilerOptions.jsx`/`jsxFactory`/`jsxImportSource` into the
        // transform when no runtime is set, and a project configured that way
        // must keep building as before.
        jsx: Some(rolldown_common::Either::Right(
            rolldown_common::JsxOptions {
                runtime: jsx.runtime.clone(),
                development: Some(!is_production),
                import_source: if classic { None } else { jsx.import_source },
                pragma: if classic { jsx.pragma } else { None },
                pragma_frag: if classic { jsx.pragma_frag } else { None },
                ..Default::default()
            },
        )),
        ..Default::default()
    })
}

/// Vite's identity define (build.ts `'process.env.NODE_ENV':
/// 'process.env.NODE_ENV'`), which holds rolldown's own `process.env.NODE_ENV`
/// replacement off where Vite's define plugin adds none: a library, a Node
/// server bundle.
fn node_env_identity_define() -> (String, String) {
    (
        "process.env.NODE_ENV".to_string(),
        "process.env.NODE_ENV".to_string(),
    )
}

/// The three spellings Vite's define plugin replaces for NODE_ENV.
fn node_env_defines(node_env: &str) -> Vec<(String, String)> {
    let json = serde_json::Value::String(node_env.to_string()).to_string();
    [
        "process.env.NODE_ENV",
        "global.process.env.NODE_ENV",
        "globalThis.process.env.NODE_ENV",
    ]
    .iter()
    .map(|k| (k.to_string(), json.clone()))
    .collect()
}

/// Vite's define plugin for a browser bundle (`keepProcessEnv: false`, the
/// default for a client consumer and the SSR webworker target): `process.env`
/// itself (and its `global.`/`globalThis.` spellings) is defined to `{}`, so
/// `process.env.SOMETHING` evaluates to `undefined` instead of throwing a
/// ReferenceError, and NODE_ENV to the resolved mode. A lib build gets neither.
fn process_env_defines(node_env: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = [
        "process.env",
        "global.process.env",
        "globalThis.process.env",
    ]
    .iter()
    .map(|k| (k.to_string(), "{}".to_string()))
    .collect();
    pairs.extend(node_env_defines(node_env));
    pairs
}

/// Vite's output `comments`: a minified build keeps none (no annotation,
/// JSDoc or legal comments), an unminified one keeps them all, and an ES
/// library keeps its annotations so a consumer can still tree-shake it.
pub(crate) fn vite_output_comments(minify: bool, es_lib: bool) -> rolldown_common::CommentsOptions {
    rolldown_common::CommentsOptions {
        legal: !minify,
        annotation: !minify || es_lib,
        jsdoc: !minify,
    }
}

/// Vite builds every environment with rolldown's `experimental.viteMode`.
/// `output.entryFileNames` / `output.chunkFileNames` for the client bundle:
/// the plugin host's word when there is one (the config's value with the
/// plugins' `outputOptions` hooks applied, a function called in the host),
/// else the config's pattern, else Vite's default under `build.assetsDir`.
fn client_file_names(
    option: &'static str,
    fact: Option<&serde_json::Value>,
    host: Option<&Arc<PluginHost>>,
    ro_opts: Option<&serde_json::Value>,
    assets_dir: &str,
) -> rolldown_common::ChunkFilenamesOutputOption {
    let default = oj_config::assets_dir_path(assets_dir, "[name]-[hash].js");
    match (fact, host) {
        (Some(value), Some(host)) => {
            crate::start_bundle::chunks::file_names(option, Some(value), Some(host), &default)
        }
        _ => ro_output_str(ro_opts, option).unwrap_or(default).into(),
    }
}

/// `experimental.chunkOptimization` of the config's rolldown options (a
/// flag, or `mergeCommonChunks` / `avoidRedundantChunkLoads`, each on by
/// default), as rolldown reads it.
fn chunk_optimization_option(
    ro: Option<&serde_json::Value>,
) -> Option<rolldown_common::ChunkOptimizationOption> {
    match ro?.get("experimental")?.get("chunkOptimization")? {
        serde_json::Value::Bool(b) => Some(rolldown_common::ChunkOptimizationOption::Bool(*b)),
        serde_json::Value::Object(o) => {
            let flag = |k: &str| {
                o.get(k)
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true)
            };
            Some(rolldown_common::ChunkOptimizationOption::Options(
                rolldown_common::ChunkOptimizationOptions {
                    merge_common_chunks: flag("mergeCommonChunks"),
                    avoid_redundant_chunk_loads: flag("avoidRedundantChunkLoads"),
                },
            ))
        }
        _ => None,
    }
}

pub(crate) fn vite_mode_experimental() -> rolldown_common::ExperimentalOptions {
    rolldown_common::ExperimentalOptions {
        vite_mode: Some(true),
        ..Default::default()
    }
}

/// The sourcemap Vite's asset, worker and CSS plugins return for the module
/// they produce (`{ mappings: "" }`): rolldown then lists no source for the
/// module, so a chunk's map names the app's code, not every stylesheet,
/// `?raw` text or asset URL it imports.
pub(crate) fn vite_asset_map() -> Option<rolldown_sourcemap::SourceMap> {
    Some(rolldown_sourcemap::empty_sourcemap())
}

/// Vite maps `build.minify: false` to rolldown's `'dce-only'`: no mangling or
/// whitespace removal, but dead code is still dropped (rolldown's `false` would
/// keep it).
pub(crate) fn rolldown_minify(on: bool) -> RawMinifyOptions {
    if on {
        RawMinifyOptions::Bool(true)
    } else {
        RawMinifyOptions::DeadCodeEliminationOnly
    }
}

/// Vite's define plugin sets `import.meta.hot` to `undefined` in every build,
/// so HMR-only code is dead and minifies away.
fn import_meta_hot_define() -> (String, String) {
    ("import.meta.hot".to_string(), "undefined".to_string())
}

/// The app's env for a build: its `.env` files (read from `envDir`, the
/// root by default, none under `envDir: false`) and NODE_ENV (default
/// `production`), against the startup snapshot; only `envPrefix` variables
/// (default `VITE_`) are exposed, as in dev.
/// The app's env for a build; an empty `envPrefix` entry fails it, as
/// Vite's resolveEnvPrefix refuses one (every variable would be exposed).
fn build_app_env(
    root: &Path,
    config: &oj_config::OjConfig,
    mode: &str,
) -> anyhow::Result<oj_env::AppEnv> {
    let prefixes = oj_config::resolve_env_prefix(config).map_err(|e| anyhow::anyhow!(e))?;
    Ok(oj_env::AppEnv::resolve_in(
        oj_env::get(),
        oj_config::env_dir(config, root).as_deref(),
        mode,
        prefixes,
        "production",
    ))
}

fn sourcemap_type(s: oj_config::Sourcemap) -> Option<SourceMapType> {
    match s {
        oj_config::Sourcemap::Off => None,
        oj_config::Sourcemap::File => Some(SourceMapType::File),
        oj_config::Sourcemap::Inline => Some(SourceMapType::Inline),
        oj_config::Sourcemap::Hidden => Some(SourceMapType::Hidden),
    }
}

/// `environments.<env>.build.sourcemap` (a boolean, `"inline"` or
/// `"hidden"`) overrides the top-level setting.
fn env_sourcemap(
    config: &oj_config::OjConfig,
    env: &str,
    default: oj_config::Sourcemap,
) -> Option<SourceMapType> {
    sourcemap_type(oj_config::environment_build_sourcemap(config, env).unwrap_or(default))
}

/// Vite's `emptyOutDir` rule (watch.ts `resolveEmptyOutDir`, prepareOutDir.ts):
/// unset means "empty it when it is inside the project root"; an outDir outside
/// root is left alone with a warning unless `build.emptyOutDir` / `--emptyOutDir`
/// says so. A `.git` directory inside outDir always survives.
fn canonical_or_self(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Vite's `resolveEmptyOutDir`: an explicit setting wins; otherwise only an outDir
/// strictly inside root is emptied. An outDir equal to root is NOT inside (Vite
/// tests `startsWith(root + "/")`); treating it as inside emptied the whole
/// project, sources included. An outside outDir is left alone with a warning.
/// `warn` lets a second caller (the failed-build cleanup) reuse the decision
/// without repeating the message.
fn out_dir_emptiable(root: &Path, out_dir: &Path, empty: Option<bool>, warn: bool) -> bool {
    if let Some(b) = empty {
        return b;
    }
    let (r, o) = (canonical_or_self(root), canonical_or_self(out_dir));
    let inside = o != r && o.starts_with(&r);
    if !inside && warn && out_dir.exists() {
        build_warning(format!(
            "oj build: (!) outDir {} is not inside project root and will not be emptied.\n\
             Use --emptyOutDir to override.",
            out_dir.display()
        ));
    }
    inside
}

/// Empty a directory the way Vite's `emptyDir(outDir, [".git"])` does: every entry
/// goes except a `.git` directory. Shared by the build-start emptying and the
/// failed-build cleanup, so both respect the same containment decision.
fn empty_dir_keep_git(out_dir: &Path) -> anyhow::Result<()> {
    if !out_dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(out_dir)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let p = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&p)?;
        } else {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

pub(crate) fn prepare_out_dir(
    root: &Path,
    out_dir: &Path,
    empty: Option<bool>,
) -> anyhow::Result<()> {
    if out_dir_emptiable(root, out_dir, empty, true) {
        // Emptying an outDir that IS the project root deletes the sources the
        // build reads, so it can never be what anyone meant, even with an explicit
        // emptyOutDir. Refuse rather than destroy the project (Vite would proceed).
        if canonical_or_self(out_dir) == canonical_or_self(root) {
            bail!(
                "build.outDir {} is the project root; refusing to empty it. Point outDir at a subdirectory.",
                out_dir.display()
            );
        }
        empty_dir_keep_git(out_dir)?;
    }
    fs::create_dir_all(out_dir)?;
    Ok(())
}

/// Whether the build loads `id` as an asset of the app at `root`: Vite's
/// `config.assetsInclude(cleanUrl(id))` in vite:asset's load, a known type
/// or a file the config's `assetsInclude` names.
fn is_build_asset(root: &Path, id: &str) -> bool {
    oj_compiler::assets::is_asset_path(root, id)
}

fn asset_mime(ext: &str) -> &'static str {
    oj_compiler::assets::asset_mime(ext)
}

/// [`b64`] undone; None for text that is not base64.
fn b64_decode(text: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .ok()
        .or_else(|| {
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(text)
                .ok()
        })
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18 & 63) as usize] as char);
        out.push(T[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// The id prefix of a public-dir file a JS module imports by its URL.
pub(crate) const PUBLIC_FILE_ID: &str = "\0oj-public:/";

/// `rest` (a root-absolute URL minus its `/`) as a file in the public dir.
pub(crate) fn public_file(public_dir: &Path, rest: &str) -> Option<PathBuf> {
    if public_dir.as_os_str().is_empty() {
        return None;
    }
    let file = public_dir.join(rest);
    file.is_file().then_some(file)
}

/// Vite's publicFileToBuiltUrl: a public file's module exports its URL under
/// the base. A relative base has no fixed prefix, so the client's URL resolves
/// against the importing chunk (rewritten when it renders); the server's URL
/// is root-absolute, as Vite resolves a
/// relative base to `/` for an SSR build. `?raw` is the file's text and
/// `?inline` its data URL, read from the public dir (vite:asset's load in
/// dev; a build decides with [`public_file_inline_expr`]).
pub(crate) fn public_file_module(
    public_dir: &Path,
    id: &str,
    base: &str,
    client: bool,
    rendered: bool,
) -> anyhow::Result<String> {
    Ok(format!(
        "export default {}",
        public_url_expr(public_dir, id, base, client, rendered)?
    ))
}

/// The JavaScript expression a public file's URL is in a module (what
/// [`public_file_module`] exports and a `new URL("/pub.png",
/// import.meta.url)` is rewritten to): a string under the base, or the
/// marker the chunk resolves when it renders (a relative base's client,
/// and every bundle under `experimental.renderBuiltUrl`, `rendered`, which
/// is asked with the chunk as the host).
fn public_url_expr(
    public_dir: &Path,
    id: &str,
    base: &str,
    client: bool,
    rendered: bool,
) -> anyhow::Result<String> {
    let (rest, query) = id.split_once('?').unwrap_or((id, ""));
    let file = || {
        public_file(public_dir, rest).ok_or_else(|| anyhow::anyhow!("public file /{rest} is gone"))
    };
    let read = |file: &Path| {
        std::fs::read(file).map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))
    };
    match asset_query_kind(query) {
        Some("raw") => {
            let text = String::from_utf8_lossy(&read(&file()?)?).into_owned();
            return Ok(json_str(&text));
        }
        Some("inline") => {
            let bytes = read(&file()?)?;
            let ext = Path::new(rest)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            return Ok(json_str(&if ext == "svg" {
                svg_data_url(&String::from_utf8_lossy(&bytes))
            } else {
                format!("data:{};base64,{}", asset_mime(ext), b64(&bytes))
            }));
        }
        _ => {}
    }
    // publicFileToBuiltUrl takes the id with its query minus `url` alone
    // (removeUrlQuery): `/pub.png?foo=1` is `/base/pub.png?foo=1`, and a
    // `no-inline` stays, as only the emitted-asset branch drops it.
    let postfix = public_file_postfix(query);
    if !rendered && !is_relative_base(base) {
        return Ok(json_str(&encode_uri_path(&format!(
            "{}{postfix}",
            with_base(rest, base)
        ))));
    }
    if !rendered && !client {
        return Ok(json_str(&encode_uri_path(&format!(
            "{}{postfix}",
            with_base(rest, "/")
        ))));
    }
    // The chunk's own path is known only when it renders.
    Ok(json_str(&public_asset_placeholder(&format!(
        "{rest}{postfix}"
    ))))
}

/// A public file imported `?inline` in a build (vite:asset's
/// resolveBuiltAsset: the id becomes the public file itself, so
/// `shouldInline` decides on the bare path): its data URL under the limit,
/// else the file emitted into the assets directory, keyed by its path under
/// the root (`public/pub.png`) as any emitted asset.
fn public_file_inline_expr(
    ctx: &PluginContext,
    root: &Path,
    public_dir: &Path,
    rest: &str,
    rule: InlineRule,
) -> anyhow::Result<String> {
    let file = public_file(public_dir, rest)
        .ok_or_else(|| anyhow::anyhow!("public file /{rest} is gone"))?;
    let bytes =
        std::fs::read(&file).map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))?;
    // The id is now the file alone: no `?inline` (or `?no-inline`) on it.
    let rule = InlineRule {
        no_inline: false,
        inline: false,
        ..rule
    };
    Ok(asset_url_expr(
        ctx,
        root,
        &file.to_string_lossy(),
        bytes,
        rule,
        "",
        None,
        false,
    )?
    .expr())
}

/// Vite's `__VITE_PUBLIC_ASSET__` marker: a public file's URL in a client
/// chunk under a relative base, rewritten by `render_asset_url_markers`.
const PUBLIC_ASSET_MARK: &str = "__OJ_PUBLIC_ASSET__";

/// Vite's `__VITE_ASSET__<ref>__` / `__VITE_CSS_URL__` markers: an emitted
/// file's URL inside a string (a `?url` stylesheet's export, a `url()` of an
/// `?inline` sheet), resolved when the chunk renders
/// (`render_asset_url_markers`): `__OJ_FILE_URL__<hex ref>__<hex postfix>__`.
const FILE_URL_MARK: &str = "__OJ_FILE_URL__";

fn hex_of(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(hex: &str) -> Option<String> {
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    String::from_utf8(bytes?).ok()
}

fn public_asset_placeholder(rest: &str) -> String {
    format!("{PUBLIC_ASSET_MARK}{}__", hex_of(rest))
}

fn file_url_placeholder(reference: &str, postfix: &str) -> String {
    format!(
        "{FILE_URL_MARK}{}__{}__",
        hex_of(reference),
        hex_of(postfix)
    )
}

/// An asset's URL as Vite's toOutputFilePathInJS gives it for a chunk: a
/// string under the base, or (a client under a relative base) the runtime
/// expression resolving it from the chunk (`new URL('x', import.meta.url).href`).
pub(crate) enum BuiltUrl {
    Text(String),
    Runtime(String),
}

impl BuiltUrl {
    /// The URL as it replaces a marker inside a string literal (Vite's
    /// renderAssetUrlInJS: the quoted text minus its quotes, or
    /// `"+<runtime>+"` spliced between the literal's quotes).
    fn in_string(&self) -> String {
        match self {
            BuiltUrl::Text(text) => {
                let mut quoted = json_str(text);
                quoted.pop();
                quoted.remove(0);
                quoted
            }
            BuiltUrl::Runtime(runtime) => format!("\"+{runtime}+\""),
        }
    }
}

impl OjCssPlugin {
    /// Whether this is a worker's own bundle (Vite's `config.isWorker`),
    /// whose iife runtime resolves from `self.location.href`.
    fn is_worker(&self) -> bool {
        !self.worker_chain.is_empty()
    }

    /// vite:asset's toOutputFilePathInJS for `path` (an outDir-relative file
    /// with its postfix, or a public file's path for [`UrlKind::Public`])
    /// read from `chunk_id`.
    fn built_url(
        &self,
        path: &str,
        kind: UrlKind,
        chunk_id: &str,
        format: OutputFormat,
    ) -> BuiltUrl {
        self.urls
            .in_js(path, kind, chunk_id, format, self.is_worker())
    }

    /// Vite's renderAssetUrlInJS (and css-post's `__VITE_CSS_URL__`
    /// resolution): each public-file marker becomes the public copy's URL
    /// relative to the chunk, each file-URL marker the emitted file's built
    /// URL (recorded as an asset the chunk imports, for the manifest), both
    /// inside the string literal that holds them.
    fn render_asset_url_markers(
        &self,
        ctx: &PluginContext,
        code: &str,
        chunk_file: &str,
        format: OutputFormat,
        sourcemap: bool,
    ) -> Option<(String, Option<rolldown_sourcemap::SourceMap>)> {
        if !code.contains(PUBLIC_ASSET_MARK) && !code.contains(FILE_URL_MARK) {
            return None;
        }
        let mut s = string_wizard::MagicString::new(code);
        let mut edits = Vec::new();
        for (mark, public) in [(PUBLIC_ASSET_MARK, true), (FILE_URL_MARK, false)] {
            let mut from = 0;
            while let Some(at) = code[from..].find(mark).map(|i| from + i) {
                let hex_start = at + mark.len();
                let Some(len) = code[hex_start..].find("__") else {
                    break;
                };
                let mut end = hex_start + len + 2;
                let first = &code[hex_start..hex_start + len];
                let replacement = if public {
                    from = end;
                    let Some(rest) = from_hex(first) else {
                        continue;
                    };
                    self.built_url(&rest, UrlKind::Public, chunk_file, format)
                } else {
                    let Some(len2) = code[end..].find("__") else {
                        break;
                    };
                    let postfix_hex = &code[end..end + len2];
                    end += len2 + 2;
                    from = end;
                    let (Some(reference), Some(postfix)) = (from_hex(first), from_hex(postfix_hex))
                    else {
                        continue;
                    };
                    let Ok(file) = ctx.get_file_name(&reference) else {
                        continue;
                    };
                    self.file_url_assets
                        .lock()
                        .unwrap()
                        .push((chunk_file.to_string(), file.to_string()));
                    self.built_url(
                        &format!("{file}{postfix}"),
                        UrlKind::Asset,
                        chunk_file,
                        format,
                    )
                };
                edits.push((at, end, replacement.in_string()));
            }
        }
        for (start, end, text) in edits {
            if s.update(start as u32, end as u32, text).is_err() {
                return None;
            }
        }
        let map = sourcemap.then(|| {
            s.source_map(string_wizard::SourceMapOptions {
                hires: string_wizard::Hires::True,
                ..Default::default()
            })
        });
        Some((s.to_string(), map))
    }
}

/// Vite 8's JSON transform (rolldown's `builtin:vite-json`, Vite's defaults
/// `namedExports: true`, `stringify: 'auto'`, minified in the build): an
/// object becomes named exports and a default object of them; a large
/// non-object becomes `JSON.parse(...)`. The output is a JavaScript module,
/// so the bundler links and patches it as one (the Start bundles' hot
/// updates depend on that: see `StartCodePlugin::transform`).
pub(crate) fn vite_json_module(id: &str, code: &str) -> rolldown_plugin::HookTransformReturn {
    vite_json_module_with(id, code, &oj_config::JsonOptions::default())
}

/// [`vite_json_module`] under the config's `json` block (`namedExports`,
/// `stringify`), as rolldown's plugin reads it: named exports for an object
/// when asked, `JSON.parse` for what `stringify` names (`true`: every
/// module; `"auto"`: one over 10kB; `false`: none).
pub(crate) fn vite_json_module_with(
    id: &str,
    code: &str,
    opts: &oj_config::JsonOptions,
) -> rolldown_plugin::HookTransformReturn {
    use oj_config::JsonStringify;
    let special = rolldown_plugin_utils::is_special_query(id);
    let json_ext = id.ends_with(".json")
        || id.rfind(".json?").is_some_and(|i| {
            let post = &id[i + 6..];
            post != "commonjs-proxy" && post != "commonjs-external"
        });
    if !json_ext || special {
        return Ok(None);
    }
    let code = rolldown_plugin_utils::strip_bom(code);
    let named_exports = opts.named_exports && code.trim_start().starts_with('{');
    let stringify = opts.stringify != JsonStringify::False
        && (opts.stringify == JsonStringify::True
            || code.len() > rolldown_plugin_utils::constants::THRESHOLD_SIZE);
    let value: serde_json::Value = serde_json::from_str(code)?;
    let js = if !named_exports && stringify {
        let minified = serde_json::to_string(&value)?;
        format!(
            "export default /*#__PURE__*/ JSON.parse({})",
            serde_json::Value::String(minified)
        )
    } else {
        rolldown_plugin_utils::data_to_esm(&value, opts.named_exports)
    };
    Ok(Some(rolldown_plugin::HookTransformOutput {
        code: Some(js),
        map: rolldown_sourcemap::SourceMap::default().into(),
        module_type: Some(rolldown_common::ModuleType::Js),
        ..Default::default()
    }))
}

/// Vite's unescapeHashPlaceholders: rolldown's `!~{id}~` hash placeholders
/// back from their `encodeURI` form, so rolldown still fills them in.
fn unescape_hash_placeholders(uri: &str) -> String {
    let mut out = String::with_capacity(uri.len());
    let mut rest = uri;
    while let Some(start) = rest.find("!~%7B") {
        let after = &rest[start + 5..];
        let id_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
            .count();
        if (1..=17).contains(&id_len) && after[id_len..].starts_with("%7D~") {
            out.push_str(&rest[..start]);
            out.push_str("!~{");
            out.push_str(&after[..id_len]);
            out.push_str("}~");
            rest = &after[id_len + 4..];
        } else {
            out.push_str(&rest[..start + 5]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Vite's joinUrlSegments.
fn join_url_segments(a: &str, b: &str) -> String {
    if a.is_empty() || b.is_empty() {
        return format!("{a}{b}");
    }
    let a = a.strip_suffix('/').unwrap_or(a);
    if b.starts_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `target` (an outDir-relative path) relative to the directory of `chunk`,
/// as `path.posix.relative(path.dirname(chunk), target)`.
fn relative_to_chunk(chunk: &str, target: &str) -> String {
    let dirs: Vec<&str> = chunk.split('/').collect();
    let dirs = &dirs[..dirs.len() - 1];
    let parts: Vec<&str> = target.split('/').collect();
    let common = dirs
        .iter()
        .zip(&parts[..parts.len() - 1])
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = "../".repeat(dirs.len() - common);
    out.push_str(&parts[common..].join("/"));
    out
}

/// Vite's relativeUrlMechanisms (build.ts), per output format; inside a
/// worker's own bundle (`is_worker`) an iife resolves from
/// `self.location.href` (its `worker-iife` mechanism), as a classic worker
/// has no document.
fn relative_url_mechanism(format: OutputFormat, is_worker: bool, relative: &str) -> String {
    let escaped = escape_id(&partial_encode_uri_path(relative));
    if is_worker && matches!(format, OutputFormat::Iife) {
        return format!("new URL('{escaped}', self.location.href).href");
    }
    let from_document = |umd: bool| {
        format!(
            "new URL('{escaped}', {}document.currentScript && document.currentScript.tagName.toUpperCase() === 'SCRIPT' && document.currentScript.src || document.baseURI).href",
            if umd { "typeof document === 'undefined' ? location.href : " } else { "" }
        )
    };
    let from_dirname = format!(
        "require('u' + 'rl').pathToFileURL(__dirname + '/{}').href",
        escape_id(relative)
    );
    match format {
        OutputFormat::Cjs => format!(
            "(typeof document === 'undefined' ? {from_dirname} : {})",
            from_document(false)
        ),
        OutputFormat::Umd => format!(
            "(typeof document === 'undefined' && typeof location === 'undefined' ? {from_dirname} : {})",
            from_document(true)
        ),
        OutputFormat::Iife => from_document(false),
        _ => format!("new URL('{escaped}', import.meta.url).href"),
    }
}

/// Vite's escapeId: the id safe inside a single-quoted JS string.
fn escape_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for ch in id.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\\n"),
            '\r' => out.push_str("\\\r"),
            '\'' | '\u{2028}' | '\u{2029}' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Vite's encodeURIPath: `encodeURI` on the path, the query kept as is.
fn encode_uri_path(uri: &str) -> String {
    if uri.starts_with("data:") {
        return uri.to_string();
    }
    let cut = uri.find(['?', '#']).unwrap_or(uri.len());
    let (path, postfix) = uri.split_at(cut);
    let mut out = String::with_capacity(uri.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out + postfix
}

/// Vite's partialEncodeURIPath: only `%` becomes `%25`.
fn partial_encode_uri_path(uri: &str) -> String {
    let cut = uri.find(['?', '#']).unwrap_or(uri.len());
    let (path, postfix) = uri.split_at(cut);
    path.replace('%', "%25") + postfix
}

/// Vite's `svgToDataURL` (asset.ts), the dev server's copy: an SVG with
/// `<text`, `<foreignObject` or nested quotes is base64 (any rewrite would
/// be unsafe); otherwise the markup is trimmed, inter-tag whitespace dropped,
/// double quotes turned single, and `% # < >` plus whitespace runs
/// percent-encoded (`%20` keeps srcset valid). A backslash stands, as in
/// Vite, in a CSS `url()` too (the sheet's bytes, so its hash, are Vite's;
/// a JavaScript string literal escapes it).
pub(crate) fn svg_data_url(text: &str) -> String {
    oj_server::svg_to_data_url(text.as_bytes())
}

/// Vite's `build.assetsInlineLimit` as `shouldInline` reads it for one
/// file: the byte limit, or a function's verdict on the file (null from the
/// function is the default limit, resolved by the caller).
#[derive(Debug, Clone, Copy)]
enum InlineLimit {
    Bytes(u64),
    Decided(bool),
}

/// What vite:asset's `shouldInline` reads beyond the file's bytes: the id's
/// own `?no-inline` / `?inline`, whether the build is a library (every asset
/// inlined) or the asset an entry of its own (never inlined), and the limit.
#[derive(Debug, Clone, Copy)]
struct InlineRule {
    no_inline: bool,
    inline: bool,
    lib: bool,
    is_entry: bool,
    limit: InlineLimit,
}

impl InlineRule {
    /// Vite's shouldInline, in its order: `?no-inline` never, `?inline`
    /// always, a library always, an entry never; then never for an `.html`
    /// file, an svg addressed by fragment (meant to be reused by id) or a
    /// Git LFS pointer, and otherwise strictly below the limit (or as the
    /// `assetsInlineLimit` function said).
    fn inlines(&self, file: &str, postfix: &str, bytes: &[u8]) -> bool {
        if self.no_inline {
            return false;
        }
        if self.inline || self.lib {
            return true;
        }
        if self.is_entry
            || file.ends_with(".html")
            || (file.ends_with(".svg") && postfix.contains('#'))
        {
            return false;
        }
        match self.limit {
            InlineLimit::Decided(inline) => inline,
            InlineLimit::Bytes(limit) => {
                (bytes.len() as u64) < limit && !is_git_lfs_placeholder(bytes)
            }
        }
    }
}

/// Vite's isGitLfsPlaceholder: a Git LFS pointer file stands for a file
/// that was not downloaded.
fn is_git_lfs_placeholder(bytes: &[u8]) -> bool {
    bytes.starts_with(b"version https://git-lfs.github.com")
}

/// Emit an asset file, or inline it as a data URL as `rule` says; the module
/// text as Vite's asset plugin writes it (it is a chunk's sourcesContent):
/// `export default "data:..."` for an inlined file, `export default
/// import.meta.ROLLUP_FILE_URL_<ref>;` for an emitted one, whose URL carries
/// `postfix` (the query minus `url` and `no-inline`, with the fragment)
/// through the `<ref>_<urlId>` form of the placeholder that
/// `resolve_file_url` reads back.
fn emit_asset_module(
    ctx: &PluginContext,
    root: &Path,
    file: &str,
    bytes: Vec<u8>,
    rule: InlineRule,
    postfix: &str,
    postfixes: &UrlPostfixes,
) -> anyhow::Result<String> {
    match asset_url_expr(
        ctx,
        root,
        file,
        bytes,
        rule,
        postfix,
        Some(postfixes),
        false,
    )? {
        AssetUrl::Inline(url) => Ok(export_default_url(&url)),
        AssetUrl::Reference(expr) => Ok(format!("export default {expr}")),
    }
}

/// An asset's built URL as vite:asset's fileToUrl gives it in a build.
enum AssetUrl {
    /// The data URL of an inlined file.
    Inline(String),
    /// The file URL reference (`import.meta.ROLLUP_FILE_URL_<ref>`), which
    /// the bundler fills in when the chunk renders (`resolve_file_url`).
    Reference(String),
}

impl AssetUrl {
    /// The URL as a JavaScript expression: what a `new URL(file,
    /// import.meta.url)` is rewritten to in place.
    fn expr(&self) -> String {
        match self {
            AssetUrl::Inline(url) => json_str(url),
            AssetUrl::Reference(expr) => expr.clone(),
        }
    }
}

/// An asset's built URL (vite:asset's fileToUrl in a build): the file inlined
/// as a data URL or emitted, with the postfix its import carries. `as_file_url`
/// (a server build's wasm) asks for the file-URL runtime form, resolved from
/// the chunk whatever the base (asset.ts resolveFileUrl's `asFileUrl`).
#[allow(clippy::too_many_arguments)]
fn asset_url_expr(
    ctx: &PluginContext,
    root: &Path,
    file: &str,
    bytes: Vec<u8>,
    rule: InlineRule,
    postfix: &str,
    postfixes: Option<&UrlPostfixes>,
    as_file_url: bool,
) -> anyhow::Result<AssetUrl> {
    let path = std::path::Path::new(file);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let inline = rule.inlines(file, postfix, &bytes);
    if inline && ext != "svg" {
        return Ok(AssetUrl::Inline(format!(
            "data:{};base64,{}",
            asset_mime(ext),
            b64(&bytes)
        )));
    }
    if inline && ext == "svg" {
        let text = String::from_utf8_lossy(&bytes);
        return Ok(AssetUrl::Inline(svg_data_url(&text)));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("asset")
        .to_string();
    // Vite emits the asset with its root-relative path as `originalFileName`,
    // which keys its manifest row and links it to the importing chunk.
    let original = Path::new(file)
        .strip_prefix(root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"));
    let reference = ctx
        .emit_file(
            rolldown_common::EmittedAsset {
                name: Some(name),
                original_file_name: original,
                source: rolldown_common::StrOrBytes::Bytes(bytes),
                ..Default::default()
            },
            None,
            None,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    if let (false, Some(postfixes)) = (postfix.is_empty() && !as_file_url, postfixes) {
        let mut postfixes = postfixes.lock().unwrap();
        let url_id = format!("q{}", postfixes.len());
        postfixes.insert(
            url_id.clone(),
            FileUrlMetadata {
                postfix: postfix.to_string(),
                as_file_url,
            },
        );
        return Ok(AssetUrl::Reference(format!(
            "import.meta.ROLLDOWN_FILE_URL_{reference}_{url_id}"
        )));
    }
    // Vite's spelling (formatBuiltAsset), which a chunk's map quotes as the
    // module's source.
    Ok(AssetUrl::Reference(format!(
        "import.meta.ROLLDOWN_FILE_URL_{reference}"
    )))
}

/// vite:asset's fileUrlMetadata for one file URL reference: the postfix
/// the import carries, and whether the URL is wanted as the file-URL
/// runtime form (a server build's wasm).
#[derive(Debug, Clone, Default)]
struct FileUrlMetadata {
    postfix: String,
    as_file_url: bool,
}

/// A JavaScript string literal of `text` (JSON's quoting).
fn json_str(text: &str) -> String {
    serde_json::to_string(text).expect("a string serializes")
}

/// `export default "<url>"`: a URL module's text, as vite:asset writes one.
fn export_default_url(url: &str) -> String {
    format!("export default {}", json_str(url))
}

/// Whether a query's params are all an asset import's: Vite's asset plugin
/// takes a known asset type whatever its query (`DEFAULT_ASSETS_RE` ends in
/// `(\?.*)?$`), the queries other plugins own excepted.
fn asset_query_only(query: &str) -> bool {
    !query.is_empty()
        && !query.split('&').any(|p| {
            matches!(
                p.split('=').next().unwrap_or(""),
                "raw"
                    | "worker"
                    | "sharedworker"
                    | "init"
                    | "react"
                    | "transform-only"
                    | "html-proxy"
                    | "inline-css"
                    | "style-attr"
                    | "import"
                    | "direct"
                    | "commonjs-proxy"
                    | "used"
            )
        })
}

/// vite:asset's postfix for an emitted asset import: the query minus the
/// `url` param (removeUrlQuery) and the `no-inline` one (resolveBuiltAsset).
fn asset_import_postfix(query: &str) -> String {
    let rest: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && *p != "url")
        .filter(|p| {
            !p.strip_prefix("no-inline").is_some_and(|tail| {
                !tail
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        })
        .collect();
    if rest.is_empty() {
        String::new()
    } else {
        format!("?{}", rest.join("&"))
    }
}

/// A public file's query as its built URL carries it: Vite's removeUrlQuery
/// drops `url` and keeps the rest.
fn public_file_postfix(query: &str) -> String {
    let rest: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && *p != "url")
        .collect();
    if rest.is_empty() {
        String::new()
    } else {
        format!("?{}", rest.join("&"))
    }
}

fn is_stylesheet_path(path: &str) -> bool {
    is_css_request(path)
}

/// Whether the load hook compiled this stylesheet id, running its "pre" and
/// "normal" plugin transforms there, so only the "post" ones are left for the
/// module that stands in for it. A plugin-served `.css` is such a module too.
/// It follows the load hook: a sheet is compiled unless it loads as `?raw`
/// text, a `?url` or `?no-inline` asset, a worker or a public file. Those are
/// the ids Vite's vite:css leaves out (worker, raw, url), as oj's resolver
/// spells them.
fn is_compiled_stylesheet(id: &str) -> bool {
    let (path, query) = id.split_once('?').unwrap_or((id, ""));
    is_stylesheet_path(path)
        && !id.starts_with(PUBLIC_FILE_ID)
        && worker_id_parts(id).is_none()
        && !query.split('&').any(|p| p == "raw")
        && !["?url", "?no-inline"].iter().any(|q| id.ends_with(q))
}

/// Vite's cssModuleRE on a file path: `x.module.css` (any CSS language).
fn is_css_module_path(file: &str) -> bool {
    let Some(at) = file.rfind(".module.") else {
        return false;
    };
    matches!(
        &file[at + ".module.".len()..],
        "css" | "less" | "sass" | "scss" | "styl" | "stylus" | "pcss" | "postcss" | "sss"
    )
}

/// Vite's workerImportMetaUrl plugin on the options of a `new Worker(new
/// URL(..), <options>)` (its getWorkerType / parseWorkerOptions): the
/// options must be static, an object literal Vite can evaluate, or at
/// least one whose `type` it can read (a literal, with any spread before
/// it); `/* @vite-ignore */` in them, or none at all, passes. `clean` is
/// `code` with its literals and comments blanked, `url_end` the end of the
/// `new URL(...)` expression.
fn check_worker_options(code: &str, clean: &str, url_end: usize) -> anyhow::Result<()> {
    let mut depth = 0i32;
    let mut end = None;
    for (i, c) in clean[url_end..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                if depth == 0 {
                    end = Some(url_end + i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let Some(end) = end else {
        return Ok(());
    };
    let Some(comma) = clean[url_end..end].find(',').map(|i| url_end + i) else {
        return Ok(());
    };
    let raw = &code[comma + 1..end];
    let opts = &clean[comma + 1..end];
    static IGNORE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ignore = IGNORE.get_or_init(|| regex::Regex::new(r"/\*\s*@vite-ignore\s*\*/").unwrap());
    if ignore.is_match(raw) {
        return Ok(());
    }
    let trimmed = opts.trim().trim_end_matches(',').trim_end();
    if trimmed.is_empty() || trimmed == "undefined" || trimmed == "null" {
        return Ok(());
    }
    let not_static = || {
        anyhow::anyhow!(
            "Vite is unable to parse the worker options as the value is not static. To ignore this error, please use /* @vite-ignore */ in the worker options."
        )
    };
    let Some(body) = trimmed
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return Err(not_static());
    };
    // The object's own properties: split on the commas at its depth.
    let mut properties: Vec<&str> = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in body.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                properties.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    properties.push(&body[start..]);
    let properties: Vec<&str> = properties
        .into_iter()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let is_literal = |value: &str| {
        let value = value.trim();
        matches!(value.as_bytes().first(), Some(b'"' | b'\'' | b'`'))
            || value.parse::<f64>().is_ok()
            || matches!(value, "true" | "false" | "null" | "undefined")
    };
    fn value_of(property: &str) -> Option<&str> {
        let mut depth = 0i32;
        for (i, c) in property.char_indices() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ':' if depth == 0 => return Some(&property[i + 1..]),
                _ => {}
            }
        }
        None
    }
    // Every value a literal (or a nested literal): Vite evaluates the
    // object and reads `type` off it.
    let evaluates = properties.iter().all(|p| {
        !p.starts_with("...")
            && value_of(p).is_some_and(|v| {
                let v = v.trim();
                is_literal(v) || v.starts_with('{') || v.starts_with('[')
            })
    });
    if evaluates {
        return Ok(());
    }
    // Otherwise Vite reads the AST: the `type` property's literal, which
    // a later spread could override.
    let mut type_index: Option<usize> = None;
    let mut last_spread: Option<usize> = None;
    for (i, p) in properties.iter().enumerate() {
        if p.starts_with("...") {
            last_spread = Some(i);
            continue;
        }
        let key = value_of(p).map_or(*p, |v| &p[..p.len() - v.len() - 1]);
        if matches!(key.trim(), "type" | "'type'" | "\"type\"") {
            type_index = Some(i);
        }
    }
    match (type_index, last_spread) {
        (None, None) => Ok(()),
        (type_index, Some(spread)) if type_index.is_none_or(|t| t < spread) => bail!(
            "Expected object spread to be used before the definition of the type property. Vite needs a static value for the type property to correctly infer it."
        ),
        (Some(t), _) => {
            let value = value_of(properties[t]).unwrap_or("");
            if is_literal(value) {
                Ok(())
            } else {
                bail!("Expected worker options type property to be a literal value.")
            }
        }
        (None, _) => Ok(()),
    }
}

/// One slot of the plugin transform chain over a stylesheet
/// ([`PluginHost::transform_phase`](oj_server::plugins::PluginHost::transform_phase));
/// a throwing plugin fails the build, as in Vite.
/// Chunks the hooks emit (`this.emitFile`) join the bundle through `emit`.
async fn css_transform_phase(
    host: Option<&oj_server::plugins::PluginHost>,
    source: String,
    id: &str,
    phase: &str,
    emit: Option<(&PluginContext, &EmitState)>,
) -> anyhow::Result<String> {
    let Some(host) = host else {
        return Ok(source);
    };
    let t = host
        .transform_phase(&source, id, phase)
        .await
        .map_err(|e| anyhow::anyhow!("plugin transform failed for {id}:\n{e}"))?;
    if let Some((ctx, emit)) = emit {
        forward_emitted_chunks(ctx, &t.chunks, emit);
    }
    Ok(t.code)
}

/// The build's stylesheet pipeline for one file, in Vite's order: the "pre"
/// plugin transforms on the raw source, Sass/Less/Stylus, Tailwind/PostCSS
/// (vite:css, a CSS module's classes scoped), the "normal" transforms on that
/// CSS, then lightningcss (minified). The "post" transforms run on the module
/// oj bundles in its place.
/// Shared by plain CSS imports, `?url` (emitted as a compiled `.css` asset) and
/// `?inline` (the compiled text), so every form of importing a stylesheet ships
/// the same CSS, as in Vite.
#[allow(clippy::too_many_arguments)]
async fn compile_stylesheet(
    root: &Path,
    host: &Option<Arc<oj_server::plugins::PluginHost>>,
    css_transform_enabled: &tokio::sync::OnceCell<bool>,
    has_postcss: bool,
    cfg: &oj_config::OjConfig,
    resolve: &oj_css::CssResolveConfig,
    path: &str,
    id: &str,
    emit: Option<(&PluginContext, &EmitState)>,
) -> anyhow::Result<oj_css::CssOutput> {
    let preprocess_lang = oj_server::sidecar::preprocess_lang(path);
    // The plugins' load hooks first (a virtual sheet, or one a plugin serves
    // in place of the file), then the file.
    let loaded = match host {
        Some(host) if host.hook_wants_load(id) => host
            .load(id)
            .await
            .map_err(|e| anyhow::anyhow!("plugin load failed for {id}:\n{e}"))?,
        _ => None,
    };
    let mut source = match loaded {
        Some(code) => code,
        None => {
            std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("cannot read {path}: {e}"))?
        }
    };
    let host = match host {
        Some(host)
            if *css_transform_enabled
                .get_or_init(|| async { host.has_transform().await })
                .await =>
        {
            Some(host.as_ref())
        }
        _ => None,
    };
    source = css_transform_phase(host, source, id, "pre", emit).await?;
    let mut sss_source = None;
    if oj_css::is_sass(path) {
        let lang = if path.ends_with(".sass") {
            "sass"
        } else {
            "scss"
        };
        let data = oj_config::css_additional_data(cfg, lang);
        let load_paths: Vec<PathBuf> = oj_config::css_load_paths(cfg, lang)
            .into_iter()
            .map(|p| root.join(p))
            .collect();
        let dir = std::path::Path::new(path).parent();
        source = oj_css::compile_sass_opts(
            &source,
            &oj_css::SassOptions {
                load_dir: dir,
                additional_data: data.as_deref(),
                load_paths: &load_paths,
                resolve: resolve.as_ref(),
            },
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    } else if let Some(lang) = preprocess_lang {
        if lang == "sss" {
            sss_source = Some(source.clone());
        }
        if let Some(data) = oj_config::css_additional_data(cfg, lang).filter(|d| !d.is_empty()) {
            source = format!("{data}\n{source}");
        }
        let opts = match lang {
            "sss" => oj_server::sidecar::sss_engine_options(&resolve.as_ref()),
            _ => oj_config::css_preprocessor_json(cfg, lang),
        };
        source = preprocess_via_engine(root, std::path::Path::new(path), &source, opts).await?;
    }
    // What Vite hands PostCSS, whose CSS-module names hash it: a SugarSS
    // sheet's own text, which PostCSS parses. Only a CSS module reads it.
    let postcss_input =
        oj_css::is_css_module(path).then(|| sss_source.unwrap_or_else(|| source.clone()));
    // Plain `@import`s are inlined (postcss-import parity) so the concatenated
    // chunk stylesheet does not carry imports that 404 from `assets/`. It runs
    // before PostCSS, as postcss-import is the first plugin of Vite's chain, so
    // imported rules go through the user's plugins too, Tailwind included.
    // Without a PostCSS config a Tailwind stylesheet resolves its own imports
    // in the tailwind engine (as the Tailwind Vite plugin does).
    let tailwind = oj_server::sidecar::is_tailwind_css(&source);
    // Whether Vite's compile pass runs lightningcss on this sheet (see
    // `oj_css::compile_css_for_build`): under `css.transformer:
    // "lightningcss"` on every sheet; under its default, PostCSS, never (a
    // sheet is PostCSS's output, or as written when nothing touches it).
    let lowered = cfg
        .css
        .as_ref()
        .and_then(|c| c.transformer.as_deref())
        .is_some_and(|t| t == "lightningcss");
    if !tailwind || has_postcss {
        // An imported `.scss` compiles under `css.preprocessorOptions.scss`
        // (additionalData, loadPaths), as the importing sheet would.
        let scss_data = oj_config::css_additional_data(cfg, "scss");
        let scss_load_paths: Vec<PathBuf> = oj_config::css_load_paths(cfg, "scss")
            .into_iter()
            .map(|p| root.join(p))
            .collect();
        if let Cow::Owned(inlined) = oj_css::inline_imports_preprocessing(
            &source,
            std::path::Path::new(path),
            &resolve.as_ref(),
            scss_data.as_deref(),
            &scss_load_paths,
            &mut Vec::new(),
        )
        .map_err(|e| anyhow::anyhow!(e))?
        {
            source = inlined;
        }
    }
    // PostCSS/Tailwind run on the preprocessor OUTPUT (Vite orders them the same
    // way), on the source as transformed so far rather than re-read from disk.
    if tailwind || has_postcss {
        source = expand_css_via_engine(root, std::path::Path::new(path), &source).await?;
    }
    let css_id = match std::path::Path::new(path).strip_prefix(root) {
        Ok(rel) => format!("/{}", rel.display()),
        Err(_) => path.to_string(),
    };
    // Vite's "normal" plugins see a CSS module with its classes scoped
    // (postcss-modules runs inside vite:css), so the scoping comes first.
    if let Some(postcss_input) = postcss_input {
        // `css.modules.exportGlobals`: a global selector's classes and ids
        // are exported as themselves.
        let export_globals = cfg
            .css
            .as_ref()
            .and_then(|c| c.modules.as_ref())
            .and_then(|m| m.export_globals)
            .unwrap_or(false);
        let scoped = oj_css::scope_css_module_opts(
            &css_id,
            &source,
            &postcss_input,
            &resolve.as_ref(),
            export_globals,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        let css = css_transform_phase(host, scoped.css, id, "normal", emit).await?;
        let out = oj_css::compile_scoped_css_for_build(&css_id, css, &resolve.as_ref(), lowered)
            .map_err(|e| anyhow::anyhow!(e))?;
        return Ok(oj_css::CssOutput {
            css: out.css,
            exports: scoped.exports,
        });
    }
    source = css_transform_phase(host, source, id, "normal", emit).await?;
    oj_css::compile_css_for_build(&css_id, source, &resolve.as_ref(), lowered)
        .map_err(|e| anyhow::anyhow!(e))
}

/// Split `spec?query` into the file and a normalized oj asset query, for Vite's
/// import queries in any combination/order: `?worker`, `?worker&inline`,
/// `?worker&url`, `?sharedworker...`, and the single `?url`/`?raw`/`?inline`/
/// `?init`/`?react`. Other queries (`?v=1`, `?tsr-split=x`) are not oj's.
pub(crate) fn split_asset_query(spec: &str) -> Option<(String, String)> {
    asset_query(spec).map(|(file, query)| (file.to_string(), query.to_string()))
}

/// [`split_asset_query`] without the copies: the file as a slice of `spec`,
/// the normalized query one of a fixed set.
pub(crate) fn asset_query(spec: &str) -> Option<(&str, &'static str)> {
    let (base, query) = spec.split_once('?')?;
    Some((base, asset_query_kind(query)?))
}

/// The normalized oj asset query of a `?`-less query (see
/// [`split_asset_query`]), None when the query is not oj's.
fn asset_query_kind(query: &str) -> Option<&'static str> {
    let params = || query.split('&').filter(|p| !p.is_empty());
    // `url`, `raw`, the workers and `init` match whole (Vite's urlRE, rawRE,
    // workerOrSharedWorkerRE); `inline` and `no-inline` as Vite's
    // word-bounded inlineRE / noInlineRE (`inline=1`, `no-inline-x` too).
    let has = |k: &str| match k {
        "inline" | "no-inline" => params().any(|p| query_has_word(p, k)),
        _ => params().any(|p| p == k),
    };
    let worker_kind = if has("worker") {
        Some("worker")
    } else if has("sharedworker") {
        Some("sharedworker")
    } else {
        None
    };
    if let Some(kind) = worker_kind {
        // Both flags survive canonicalization: the BUILD inlines when
        // `&inline` is present (Vite's bundled precedence), while unbundled
        // dev ignores it and serves `&url` -- each consumer picks.
        return Some(match (kind, has("inline"), has("url")) {
            ("worker", false, false) => "worker",
            ("worker", true, false) => "worker&inline",
            ("worker", false, true) => "worker&url",
            ("worker", true, true) => "worker&inline&url",
            (_, false, false) => "sharedworker",
            (_, true, false) => "sharedworker&inline",
            (_, false, true) => "sharedworker&url",
            (_, true, true) => "sharedworker&inline&url",
        });
    }
    // Vite's rawRE (`(\?|&)raw(?:&|$)`) takes `raw` anywhere in the query,
    // and vite:asset reads it before `url` or `inline`.
    if has("raw") {
        return Some("raw");
    }
    // Vite's combinable asset queries (urlRE/inlineRE/noInlineRE match in any
    // position): `no-inline` always wins (the asset is emitted, never
    // data-URI'd -- asset.ts shouldInline checks it first), `inline` beats
    // `url` otherwise. `init`/`react` never combine in Vite's grammar.
    if params().next().is_some()
        && params()
            .all(|p| p == "url" || query_has_word(p, "inline") || query_has_word(p, "no-inline"))
    {
        return Some(if has("no-inline") {
            "no-inline"
        } else if has("inline") {
            "inline"
        } else {
            "url"
        });
    }
    ["init", "react"]
        .into_iter()
        .find(|&kind| params().count() == 1 && has(kind))
        .map(|v| v as _)
}

/// `oj_server::has_word_param` for a `?`-less query: whether it has `name`
/// as Vite's word-bounded regexes read it (`inline`, `inline=1`, `inline-x`,
/// never `inlinex`).
fn query_has_word(query: &str, name: &str) -> bool {
    query.split('&').any(|kv| {
        kv.strip_prefix(name).is_some_and(|rest| {
            !rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// `(file, ctor, inline, url)` for a resolved worker id (`x.ts?worker&inline`).
fn worker_id_parts(id: &str) -> Option<(&str, &'static str, bool, bool)> {
    let (file, query) = id.split_once('?')?;
    let params: Vec<&str> = query.split('&').collect();
    let ctor = if params.contains(&"worker") {
        "Worker"
    } else if params.contains(&"sharedworker") {
        "SharedWorker"
    } else {
        return None;
    };
    Some((
        file,
        ctor,
        params.contains(&"inline"),
        params.contains(&"url"),
    ))
}

/// A worker bundle's options (Vite's `bundleWorkerEntry`): the app's resolve
/// (alias, conditions), transform (target, JSX), define and minify settings.
/// `opts` is None for a bare browser bundle (server and library builds).
fn worker_bundler_options(
    root: &Path,
    file: &str,
    opts: Option<&Arc<WorkerBundleOpts>>,
) -> BundlerOptions {
    BundlerOptions {
        input: Some(vec![InputItem {
            name: Some(
                Path::new(file)
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or("worker")
                    .to_string(),
            ),
            import: file.to_string(),
        }]),
        cwd: Some(root.to_path_buf()),
        // `worker.format`: Vite's default "iife" wraps the worker in a
        // function (one chunk, no splitting), "es" makes it a module.
        format: Some(if worker_is_module(opts) {
            OutputFormat::Esm
        } else {
            OutputFormat::Iife
        }),
        code_splitting: (!worker_is_module(opts))
            .then_some(rolldown_common::CodeSplittingMode::Bool(false)),
        platform: Some(rolldown::Platform::Browser),
        resolve: opts.and_then(|o| rolldown_resolve(root, &o.config, "client")),
        transform: opts.and_then(|o| transform_options(&o.config, o.is_production, "client")),
        define: opts.map(|o| o.define.iter().cloned().collect()),
        minify: Some(worker_minify(
            opts.map_or(oj_config::Minifier::Oxc, |o| o.minifier),
        )),
        // Vite's default `sourcemapIgnoreList` (/node_modules/), as the
        // app's bundles have it.
        sourcemap_ignore_list: ro_sourcemap_options(None).ignore_list,
        // bundleWorkerEntry: `experimental: { ...rolldownOptions.experimental,
        // viteMode: true }`, as the app's bundles.
        experimental: Some(vite_mode_experimental()),
        ..Default::default()
    }
}

/// Whether the build's worker bundles are modules (`worker.format: "es"`);
/// with no config (no vite.config), Vite's default: classic.
fn worker_is_module(opts: Option<&Arc<WorkerBundleOpts>>) -> bool {
    opts.is_some_and(|o| oj_config::worker_is_module(&o.config))
}

/// Vite's worker-post transform for a classic (`iife`) worker bundle: the
/// worker's `import.meta`, which a classic script has not, becomes
/// `_vite_importMeta` (its `url` `self.location.href`). Last among the
/// bundle's plugins, as Vite's `order: "post"` transform runs.
#[derive(Debug)]
struct ClassicWorkerImportMeta;

impl Plugin for ClassicWorkerImportMeta {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:classic-worker-import-meta")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::Transform
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        if !matches!(
            args.module_type,
            rolldown_common::ModuleType::Js
                | rolldown_common::ModuleType::Jsx
                | rolldown_common::ModuleType::Ts
                | rolldown_common::ModuleType::Tsx
        ) {
            return Ok(None);
        }
        Ok(
            oj_compiler::meta_glob::rewrite_classic_worker_import_meta(args.code).map(|code| {
                HookTransformOutput {
                    code: Some(code),
                    ..Default::default()
                }
            }),
        )
    }
}

/// Vite's vite:oxc for a plain build: a TypeScript or JSX module is lowered
/// to JavaScript here, ahead of rolldown, as Vite's plugin lowers it, so
/// rolldown's own TypeScript transform never runs on the app's modules.
/// rolldown fixes that transform's `optimize_enums` on, which inlines an
/// enum's members and drops the enum; Vite keeps the enum object.
struct ViteOxcSlot {
    lower: Arc<crate::start_bundle::vite_transform::ViteTransform>,
    sourcemap: bool,
}

impl std::fmt::Debug for ViteOxcSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ViteOxcSlot")
    }
}

impl Plugin for ViteOxcSlot {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:vite-oxc")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::Transform
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        if !self.lower.handles(args.id) {
            return Ok(None);
        }
        // The map as oxc built it: rolldown takes the value, no JSON between.
        let (code, map) = self.lower.lower_map(args.id, args.code, self.sourcemap)?;
        let map = map.map_or(rolldown_plugin::HookTransformOutputMap::Omitted, Into::into);
        Ok(Some(HookTransformOutput {
            code: Some(code),
            map,
            module_type: Some(rolldown_common::ModuleType::Js),
            ..Default::default()
        }))
    }
}

/// Vite's wasm helper module (`vite:wasm-helper`), which a `?init` module
/// imports: the compile options, a fetch that streams when the server says
/// `application/wasm`, a compile that reads a data URL, and `initWasm`.
pub(crate) const WASM_HELPER_ID: &str = "\0vite/wasm-helper.js";

/// The helper's text, as Vite 8.4 writes it (its functions' `toString()`):
/// a server bundle's `compileFromUrl` reads the file next to the chunk
/// (Vite's `compileFromFile` under `consumer === 'server'`), a browser's
/// fetches it.
pub(crate) fn wasm_helper_js(server: bool) -> String {
    let compile_from = if server {
        WASM_COMPILE_FROM_FILE_JS
    } else {
        WASM_COMPILE_FROM_URL_JS
    };
    format!("{WASM_HELPER_HEAD_JS}{compile_from}{WASM_HELPER_TAIL_JS}")
}

const WASM_HELPER_HEAD_JS: &str = r#"
const wasmCompileOptions = {"builtins":["js-string"],"importedStringConstants":"wasm:js/string-constants"}
const compileFromUrl = "#;

const WASM_COMPILE_FROM_URL_JS: &str = r#"async (url) => {
	const response = await fetch(url);
	const contentType = response.headers.get("Content-Type") || "";
	if ("compileStreaming" in WebAssembly && contentType.startsWith("application/wasm")) return WebAssembly.compileStreaming(response, wasmCompileOptions);
	else {
		const buffer = await response.arrayBuffer();
		return WebAssembly.compile(buffer, wasmCompileOptions);
	}
}"#;

const WASM_COMPILE_FROM_FILE_JS: &str = r#"async (fileUrlString) => {
	const { readFile } = await import("node:fs/promises");
	const buffer = await readFile(new URL(
		fileUrlString,
		/** #__KEEP__ */
		import.meta.url
	));
	return WebAssembly.compile(buffer, wasmCompileOptions);
}"#;

const WASM_HELPER_TAIL_JS: &str = r#"
export const compileWasm = async (url) => {
	if (url.startsWith("data:")) {
		const urlContent = url.replace(/^data:.*?base64,/, "");
		let bytes;
		if (typeof Buffer === "function" && typeof Buffer.from === "function") bytes = Buffer.from(urlContent, "base64");
		else if (typeof atob === "function") {
			const binaryString = atob(urlContent);
			bytes = new Uint8Array(binaryString.length);
			for (let i = 0; i < binaryString.length; i++) bytes[i] = binaryString.charCodeAt(i);
		} else throw new Error("Failed to decode base64-encoded data URL, Buffer and atob are not supported");
		return WebAssembly.compile(bytes, wasmCompileOptions);
	}
	return compileFromUrl(url);
}
export const initWasm = async (url, opts = {}) => {
	return WebAssembly.instantiate(await compileWasm(url), opts);
}
"#;

/// Vite's wasm plugin ids past `?init`: a `.wasm` imported as a module (the
/// WebAssembly ESM integration, `wasmDirectRE`), its `?source` (a compiled
/// `WebAssembly.Module`) and the instance layer behind a module exporting a
/// global (`?vite-wasm-instance`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WasmModuleKind {
    Direct,
    Source,
    Instance,
}

fn wasm_module_kind(id: &str) -> Option<WasmModuleKind> {
    if id.starts_with('\0') {
        return None;
    }
    let (path, query) = id.split_once('?').unwrap_or((id, ""));
    if !path.ends_with(".wasm") {
        return None;
    }
    if query.is_empty() {
        Some(WasmModuleKind::Direct)
    } else if query == "source" || query.starts_with("source&") {
        Some(WasmModuleKind::Source)
    } else if query.split('&').any(|p| p == "vite-wasm-instance") {
        Some(WasmModuleKind::Instance)
    } else {
        None
    }
}

/// Vite's wasm plugin for a `.wasm` module: `?source` compiles the file
/// (`compileWasm`), a direct import instantiates it with glue code over its
/// imports and exports (parsed off the binary), and a module exporting a
/// global is a thin wrapper over its instance layer, unwrapping the
/// globals for JavaScript. The file's URL is any asset's (`fileToUrl`); a
/// server build's resolves as a file URL.
#[allow(clippy::too_many_arguments)]
fn wasm_esm_module(
    ctx: &PluginContext,
    root: &Path,
    file: &str,
    bytes: &[u8],
    kind: WasmModuleKind,
    rule: InlineRule,
    postfixes: &UrlPostfixes,
    server: bool,
) -> anyhow::Result<String> {
    let info = match kind {
        WasmModuleKind::Source => None,
        WasmModuleKind::Direct | WasmModuleKind::Instance => {
            Some(parse_wasm(bytes).map_err(|e| {
                anyhow::anyhow!("Failed to parse WASM file {}: {e}", json_str(file))
            })?)
        }
    };
    if let (WasmModuleKind::Direct, Some(info)) = (kind, &info) {
        if info.has_global_export {
            return Ok(wasm_wrapper_glue(
                info,
                &format!("{file}?vite-wasm-instance"),
            ));
        }
    }
    let url_expr = asset_url_expr(
        ctx,
        root,
        file,
        bytes.to_vec(),
        rule,
        "",
        Some(postfixes),
        server,
    )?
    .expr();
    let Some(info) = info else {
        return Ok(format!(
            "\nimport {{ compileWasm }} from \"{WASM_HELPER_ID}\"\nexport default await compileWasm({url_expr})\n"
        ));
    };
    let glue = wasm_instance_glue(&info, "__vite__initWasm", "__vite__wasmUrl");
    Ok(format!(
        "\nimport {{ initWasm as __vite__initWasm }} from \"{WASM_HELPER_ID}\"\nconst __vite__wasmUrl = {url_expr}\n{glue}\n"
    ))
}

/// What Vite's `parseWasm` reads off a module through `WebAssembly.Module`:
/// its imports by module (the engine-provided `wasm:` ones left out) and
/// its exports, each marked where it is a global.
#[derive(Debug, Default, PartialEq, Eq)]
struct WasmInfo {
    imports: Vec<(String, Vec<WasmName>)>,
    exports: Vec<WasmName>,
    has_global_export: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct WasmName {
    name: String,
    is_global: bool,
}

/// The import and export sections of a WebAssembly binary.
fn parse_wasm(bytes: &[u8]) -> Result<WasmInfo, String> {
    struct Reader<'a> {
        bytes: &'a [u8],
        at: usize,
    }
    impl Reader<'_> {
        fn byte(&mut self) -> Result<u8, String> {
            let b = *self.bytes.get(self.at).ok_or("unexpected end of binary")?;
            self.at += 1;
            Ok(b)
        }
        fn leb(&mut self) -> Result<u64, String> {
            let (mut value, mut shift) = (0u64, 0u32);
            loop {
                let b = self.byte()?;
                if shift < 64 {
                    value |= u64::from(b & 0x7f) << shift;
                }
                shift += 7;
                if b & 0x80 == 0 {
                    return Ok(value);
                }
                if shift > 70 {
                    return Err("invalid LEB128 integer".into());
                }
            }
        }
        /// A signed LEB128 (a heap type), skipped.
        fn sleb(&mut self) -> Result<(), String> {
            while self.byte()? & 0x80 != 0 {}
            Ok(())
        }
        fn name(&mut self) -> Result<String, String> {
            let len = usize::try_from(self.leb()?).map_err(|_| "name too long")?;
            let end = self.at.checked_add(len).filter(|e| *e <= self.bytes.len());
            let end = end.ok_or("unexpected end of binary")?;
            let s = std::str::from_utf8(&self.bytes[self.at..end]).map_err(|e| e.to_string())?;
            self.at = end;
            Ok(s.to_string())
        }
        /// A value or reference type: one byte, a typed reference's heap
        /// type after it.
        fn valtype(&mut self) -> Result<(), String> {
            if matches!(self.byte()?, 0x63 | 0x64) {
                self.sleb()?;
            }
            Ok(())
        }
        fn limits(&mut self) -> Result<(), String> {
            let flags = self.byte()?;
            self.leb()?;
            if flags & 1 != 0 {
                self.leb()?;
            }
            Ok(())
        }
    }
    if bytes.len() < 8 || &bytes[..4] != b"\0asm" {
        return Err("expected magic word 00 61 73 6d".into());
    }
    if bytes[4..8] != [1, 0, 0, 0] {
        return Err("expected version 01 00 00 00".into());
    }
    let reserved = ["wasm:js-string", "wasm:js/string-constants"];
    let mut r = Reader { bytes, at: 8 };
    let mut info = WasmInfo::default();
    while r.at < bytes.len() {
        let id = r.byte()?;
        let size = usize::try_from(r.leb()?).map_err(|_| "section too long")?;
        let end =
            r.at.checked_add(size)
                .filter(|e| *e <= bytes.len())
                .ok_or("section size out of bounds")?;
        match id {
            2 => {
                let count = r.leb()?;
                for _ in 0..count {
                    let module = r.name()?;
                    let name = r.name()?;
                    let kind = r.byte()?;
                    let is_global = kind == 3;
                    match kind {
                        0 => {
                            r.leb()?;
                        }
                        1 => {
                            r.valtype()?;
                            r.limits()?;
                        }
                        2 => r.limits()?,
                        3 => {
                            r.valtype()?;
                            r.byte()?;
                        }
                        4 => {
                            r.byte()?;
                            r.leb()?;
                        }
                        other => return Err(format!("invalid import kind {other}")),
                    }
                    if reserved.contains(&module.as_str()) {
                        continue;
                    }
                    let entry = WasmName { name, is_global };
                    match info.imports.iter_mut().find(|(from, _)| *from == module) {
                        Some((_, names)) => names.push(entry),
                        None => info.imports.push((module, vec![entry])),
                    }
                }
            }
            7 => {
                let count = r.leb()?;
                for _ in 0..count {
                    let name = r.name()?;
                    let is_global = r.byte()? == 3;
                    r.leb()?;
                    info.has_global_export |= is_global;
                    info.exports.push(WasmName { name, is_global });
                }
            }
            _ => {}
        }
        r.at = end;
    }
    Ok(info)
}

/// Vite's isValidJsDeclareName: an identifier that is no reserved word.
fn is_valid_js_declare_name(name: &str) -> bool {
    const RESERVED: &[&str] = &[
        "abstract",
        "boolean",
        "break",
        "byte",
        "case",
        "catch",
        "char",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "double",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "final",
        "finally",
        "float",
        "for",
        "function",
        "goto",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "int",
        "interface",
        "let",
        "long",
        "native",
        "new",
        "null",
        "package",
        "private",
        "protected",
        "public",
        "return",
        "short",
        "static",
        "super",
        "switch",
        "synchronized",
        "this",
        "throw",
        "throws",
        "transient",
        "true",
        "try",
        "typeof",
        "var",
        "void",
        "volatile",
        "while",
        "with",
        "yield",
    ];
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    !RESERVED.contains(&name)
        && (first == '$' || first == '_' || first.is_alphabetic())
        && chars.all(|c| c == '$' || c == '_' || c.is_alphanumeric())
}

fn wasm_export_name(name: &str) -> String {
    if is_valid_js_declare_name(name) {
        name.to_string()
    } else {
        json_str(name)
    }
}

/// Vite's codegenSimpleObject: `{ key: value, ... }`, nested.
enum WasmObject {
    Value(String),
    Object(Vec<(String, WasmObject)>),
}

fn codegen_wasm_object(entries: &[(String, WasmObject)]) -> String {
    if entries.is_empty() {
        return "{}".to_string();
    }
    let fields: Vec<String> = entries
        .iter()
        .map(|(key, value)| {
            let value = match value {
                WasmObject::Value(v) => v.clone(),
                WasmObject::Object(o) => codegen_wasm_object(o),
            };
            format!("{key}: {value}")
        })
        .collect();
    format!("{{ {} }}", fields.join(", "))
}

/// Vite's generateInstanceGlue: the module instantiated over its imports
/// (a global import from the exporter's instance layer, so it gets the
/// `WebAssembly.Global`), its exports re-exported as they are.
fn wasm_instance_glue(info: &WasmInfo, init_wasm: &str, wasm_url: &str) -> String {
    let mut import_statements: Vec<String> = Vec::new();
    let import_object: Vec<(String, WasmObject)> = info
        .imports
        .iter()
        .enumerate()
        .map(|(i, (from, names))| {
            let mut value = Vec::new();
            let others: Vec<&WasmName> = names.iter().filter(|n| !n.is_global).collect();
            let globals: Vec<&WasmName> = names.iter().filter(|n| n.is_global).collect();
            if !others.is_empty() {
                let ns = format!("__vite__wasmImport_{i}");
                import_statements.push(format!("import * as {ns} from {};", json_str(from)));
                for n in others {
                    value.push((
                        json_str(&n.name),
                        WasmObject::Value(format!("{ns}[{}]", json_str(&n.name))),
                    ));
                }
            }
            if !globals.is_empty() {
                let ns = format!("__vite__wasmImportInstance_{i}");
                import_statements.push(format!(
                    "import * as {ns} from {};",
                    json_str(&format!("{from}?vite-wasm-instance"))
                ));
                for n in globals {
                    value.push((
                        json_str(&n.name),
                        WasmObject::Value(format!("{ns}[{}]", json_str(&n.name))),
                    ));
                }
            }
            (json_str(from), WasmObject::Object(value))
        })
        .collect();
    let init_code = format!(
        "const __vite__wasmModule = (await {init_wasm}({wasm_url}, {})).exports;",
        codegen_wasm_object(&import_object)
    );
    let mut lines = import_statements;
    lines.push(init_code);
    if info.exports.is_empty() {
        return lines.join("\n");
    }
    let mut export_statements: Vec<String> = Vec::new();
    let mut placeholders: std::collections::HashMap<&str, String> =
        std::collections::HashMap::new();
    for (index, WasmName { name, .. }) in info.exports.iter().enumerate() {
        if is_valid_js_declare_name(name) {
            export_statements.push(format!("  {name},"));
        } else {
            let placeholder = format!("__vite__wasmExport_{index}");
            export_statements.push(format!("  {}: {placeholder},", json_str(name)));
            placeholders.insert(name, placeholder);
        }
    }
    if placeholders.is_empty() {
        export_statements.insert(0, "export const {".to_string());
        export_statements.push("} = __vite__wasmModule;".to_string());
    } else {
        export_statements.insert(0, "const {".to_string());
        export_statements.push("} = __vite__wasmModule;".to_string());
        export_statements.push("export {".to_string());
        for WasmName { name, .. } in &info.exports {
            match placeholders.get(name.as_str()) {
                Some(local) => export_statements.push(format!("  {local} as {},", json_str(name))),
                None => export_statements.push(format!("  {name},")),
            }
        }
        export_statements.push("};".to_string());
    }
    lines.extend(export_statements);
    lines.join("\n")
}

/// Vite's generateWrapperGlue: the module of a wasm exporting a global
/// re-exports its instance layer, each global replaced by its value.
fn wasm_wrapper_glue(info: &WasmInfo, instance_id: &str) -> String {
    let literal = json_str(instance_id);
    let mut lines = vec![format!("export * from {literal};")];
    if info.exports.iter().any(|e| e.name == "default") {
        lines.push(format!("export {{ default }} from {literal};"));
    }
    let mut imports = Vec::new();
    let mut bindings = Vec::new();
    let mut unwraps = Vec::new();
    let mut re_exports = Vec::new();
    for (index, WasmName { name, is_global }) in info.exports.iter().enumerate() {
        if !is_global || name == "default" {
            continue;
        }
        let alias = format!("__vite__wasmGlobal_{index}");
        imports.push(format!("{} as {alias}", wasm_export_name(name)));
        let binding = if is_valid_js_declare_name(name) {
            name.clone()
        } else {
            format!("__vite__wasmGlobalValue_{index}")
        };
        unwraps.push(format!("try {{ {binding} = {alias}.value; }} catch {{}}"));
        re_exports.push(if binding == *name {
            name.clone()
        } else {
            format!("{binding} as {}", json_str(name))
        });
        bindings.push(binding);
    }
    if !bindings.is_empty() {
        lines.push(format!(
            "import {{ {} }} from {literal};",
            imports.join(", ")
        ));
        lines.push(format!("let {};", bindings.join(", ")));
        lines.extend(unwraps);
        lines.push(format!("export {{ {} }};", re_exports.join(", ")));
    }
    lines.join("\n")
}

/// Vite's wasm-helper transform: the source phase imports of a `.wasm`
/// (`import source m from './m.wasm'`, `import.source('./m.wasm')`) become
/// plain imports of its `?source` module, the compiled `WebAssembly.Module`
/// (a dynamic one resolves to the module source, not the namespace). None
/// when the module has none.
fn rewrite_wasm_source_phase(code: &str) -> Option<String> {
    static GATE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static STATIC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static DYNAMIC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let gate = GATE.get_or_init(|| {
        regex::Regex::new(r"\bimport\s+source\s+\S+\s+from\b|\bimport\s*\.\s*source\b").unwrap()
    });
    if !gate.is_match(code) {
        return None;
    }
    let clean = oj_compiler::meta_glob::strip_literals(code);
    let static_re = STATIC.get_or_init(|| {
        regex::Regex::new(r#"\bimport\s+(source\s+)[A-Za-z_$][\w$]*\s+from\s+(['"][^'"]*['"])"#)
            .unwrap()
    });
    let dynamic_re = DYNAMIC.get_or_init(|| {
        regex::Regex::new(r#"\bimport(\s*\.\s*source)\s*\(\s*(['"][^'"]*['"])\s*\)"#).unwrap()
    });
    let sourced = |spec: &str| {
        let (url, hash) = spec.split_once('#').unwrap_or((spec, ""));
        let (path, search) = url.split_once('?').unwrap_or((url, ""));
        let rest = if search.is_empty() {
            String::new()
        } else {
            format!("&{search}")
        };
        let hash = if hash.is_empty() {
            String::new()
        } else {
            format!("#{hash}")
        };
        format!("{path}?source{rest}{hash}")
    };
    let is_wasm = |spec: &str| {
        spec.split(['?', '#'])
            .next()
            .unwrap_or(spec)
            .ends_with(".wasm")
    };
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for caps in static_re.captures_iter(&clean) {
        let keyword = caps.get(1).expect("source keyword");
        let literal = caps.get(2).expect("specifier");
        let spec = &code[literal.start() + 1..literal.end() - 1];
        if !is_wasm(spec) {
            continue;
        }
        edits.push((keyword.start(), keyword.end(), String::new()));
        edits.push((literal.start(), literal.end(), json_str(&sourced(spec))));
    }
    for caps in dynamic_re.captures_iter(&clean) {
        let whole = caps.get(0).expect("call");
        let phase = caps.get(1).expect("source phase");
        let literal = caps.get(2).expect("specifier");
        let spec = &code[literal.start() + 1..literal.end() - 1];
        if !is_wasm(spec) {
            continue;
        }
        edits.push((phase.start(), phase.end(), String::new()));
        edits.push((literal.start(), literal.end(), json_str(&sourced(spec))));
        edits.push((
            whole.end(),
            whole.end(),
            ".then((m) => m.default)".to_string(),
        ));
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(start, _, _)| *start);
    let mut out = String::with_capacity(code.len() + 64);
    let mut last = 0;
    for (start, end, text) in edits {
        out.push_str(&code[last..start]);
        out.push_str(&text);
        last = end;
    }
    out.push_str(&code[last..]);
    Some(out)
}

/// A worker bundle's rolldown minify, as Vite's bundleWorkerEntry sets it:
/// rolldown's own under `"oxc"`, `'dce-only'` under `false`, and nothing
/// under `"esbuild"`, which rolldown takes as `'dce-only'` too. Under esbuild
/// the host's vite:esbuild-transpile mangles and compresses each chunk in
/// renderChunk, and rolldown's pass prints the result again with its own
/// whitespace, so a worker chunk keeps its lines where the page's lose
/// theirs; oj minified the worker in full and its chunk was 20% to 30%
/// smaller than Vite's.
pub(crate) fn worker_minify(minifier: oj_config::Minifier) -> RawMinifyOptions {
    match minifier {
        oj_config::Minifier::Oxc => RawMinifyOptions::Bool(true),
        oj_config::Minifier::Esbuild | oj_config::Minifier::Off => {
            RawMinifyOptions::DeadCodeEliminationOnly
        }
    }
}

/// Vite's bundleWorkerEntry: the worker bundled with `worker.plugins` called
/// afresh (their stylesheet hooks included), in a container closed with the
/// bundle; `buildEnd` and `closeBundle` run as for any bundle. The entry's
/// code travels inside the importer (`?worker&inline`), so the entry is no
/// file of its own; its other files are the importer's to write.
async fn bundle_worker_inline(
    root: &Path,
    file: &str,
    opts: Option<&Arc<WorkerBundleOpts>>,
    mut nested: OjCssPlugin,
) -> anyhow::Result<Arc<WorkerOutcome>> {
    let container = WorkerContainer::open(opts, &nested.worker_chain).await?;
    nested.host = container.host();
    let built = bundle_worker_with(root, file, opts, nested, container.host()).await;
    container.close().await;
    Ok(Arc::new(WorkerOutcome {
        built: Arc::new(built?),
        reference: None,
    }))
}

/// [`bundle_worker_inline`] for a `?worker` entry that is a file of its own:
/// the entry chunk is emitted into the importing bundle under its name (as
/// Vite's generateEntryUrlExpr emits it, once per importing bundle), so the
/// importer's `import.meta.ROLLUP_FILE_URL_<ref>` names it.
async fn bundle_worker_entry(
    ctx: &PluginContext,
    root: &Path,
    file: &str,
    opts: Option<&Arc<WorkerBundleOpts>>,
    mut nested: OjCssPlugin,
) -> anyhow::Result<Arc<WorkerOutcome>> {
    let container = WorkerContainer::open(opts, &nested.worker_chain).await?;
    nested.host = container.host();
    let built = bundle_worker_with(root, file, opts, nested, container.host()).await;
    container.close().await;
    let built = built?;
    let reference = ctx
        .emit_file(
            rolldown_common::EmittedAsset {
                file_name: Some(built.entry_file.clone().into()),
                source: rolldown_common::StrOrBytes::Str(built.entry_code.clone()),
                ..Default::default()
            },
            None,
            None,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(Arc::new(WorkerOutcome {
        built: Arc::new(built),
        reference: Some(reference.to_string()),
    }))
}

/// A worker entry's own bundle, as Vite's `bundleWorkerEntry` builds it:
/// apart from the importing bundle's module graph, so nothing document-only
/// (the preload helper, CSS injection) reaches the worker, with its chunks
/// split and named under `assetsDir`, its exports dropped
/// (`preserveEntrySignatures: false`) and the app's vite:oxc slot lowering
/// its TypeScript ahead of rolldown. `nested` is the plugin for that inner
/// bundle, built by the caller. Returns the entry chunk and every other
/// output file: the other chunks, their source maps (rolldown's output has
/// them under `build.sourcemap` `true` and `hidden`, none for `inline`) and
/// the assets.
async fn bundle_worker_with(
    root: &Path,
    file: &str,
    opts: Option<&Arc<WorkerBundleOpts>>,
    nested: OjCssPlugin,
    container: Option<Arc<PluginHost>>,
) -> anyhow::Result<WorkerBuilt> {
    let names = |tail: &str| {
        oj_config::assets_dir_path(opts.map_or("assets", |o| o.assets_dir.as_str()), tail)
    };
    // A worker bundle resolves as Vite's: the aliases first, then
    // `worker.plugins` (their container), vite:oxc, the nested pipeline,
    // then tsconfig `paths` and `resolve.dedupe` after the app's plugins.
    let mut plugins: Vec<SharedPluginable> = opts
        .map(|o| resolve_plugins(root, &o.config))
        .unwrap_or_default();
    if let Some(container) = &container {
        plugins.push(Pluginable::new_shared(
            OjUserPlugin::new(
                Arc::clone(container),
                Arc::new(EmitState::new(root.to_path_buf())),
                container.build_hook_plan().await,
                opts.map(|o| bundle_graph::jsx_config(&o.config))
                    .unwrap_or_default(),
            )
            .with_build_end(),
        ));
    }
    if let Some(o) = opts {
        plugins.push(Pluginable::new_shared(ViteOxcSlot {
            lower: Arc::new(
                crate::start_bundle::vite_transform::ViteTransform::new(
                    root.to_path_buf(),
                    false,
                    transform_options(&o.config, o.is_production, "client").unwrap_or_default(),
                )
                .with_jsx_inject(o.config.jsx_inject())
                .with_filters(o.oxc_filters.as_ref()),
            ),
            sourcemap: o.sourcemap.is_some(),
        }));
    }
    // The worker's own `?url` imports (vite:asset's importedAssetsFromFileUrl
    // of its chunks): the manifest row of each chunk lists them.
    let worker_file_urls = Arc::clone(&nested.file_url_assets);
    plugins.push(Pluginable::new_shared(nested));
    plugins.extend(opts.and_then(|o| tsconfig_paths_plugin(root, &o.config, "client", true)));
    plugins.extend(opts.and_then(|o| dedupe_plugin(root, oj_config::resolve_dedupe(&o.config))));
    // Vite's load fallback (a post plugin of every build, a worker's
    // included): a queried file no plugin loaded is read from disk.
    plugins.push(Pluginable::new_shared(ViteLoadFallback));
    if !worker_is_module(opts) {
        plugins.push(Pluginable::new_shared(ClassicWorkerImportMeta));
    }
    // Vite's bundleWorkerEntry spreads `worker.rolldownOptions` into the
    // bundle (its `external` here) and its `output` (the first of an array)
    // into the generate call, over the assetsDir file-name defaults.
    let worker_ro = opts.and_then(|o| oj_config::worker_rolldown_options(&o.config));
    let worker_out =
        |key: &str, default: String| -> String { ro_output_str(worker_ro, key).unwrap_or(default) };
    let worker_external = ro_external(worker_ro);
    let mut bundler = BundlerBuilder::default()
        .with_plugins(plugins)
        .with_options(BundlerOptions {
            entry_filenames: Some(worker_out("entryFileNames", names("[name]-[hash].js")).into()),
            chunk_filenames: Some(worker_out("chunkFileNames", names("[name]-[hash].js")).into()),
            asset_filenames: Some(
                worker_out("assetFileNames", names("[name]-[hash][extname]")).into(),
            ),
            external: (!worker_external.is_empty())
                .then(|| rolldown::IsExternal::StringOrRegex(worker_external)),
            sourcemap: opts.and_then(|o| o.sourcemap),
            preserve_entry_signatures: Some(rolldown_common::PreserveEntrySignatures::False),
            ..worker_bundler_options(root, file, opts)
        })
        .build()
        .map_err(rolldown_failure!("worker init failed"))?;
    let out = bundler.generate().await;
    // `bundle.close()` in Vite's `finally`: closeBundle.
    let closed = bundler.close().await;
    let out = out.map_err(rolldown_failure!("worker build failed for {file}"))?;
    closed.map_err(rolldown_failure!("worker close failed for {file}"))?;
    let imported_assets = {
        let file_urls = worker_file_urls.lock().unwrap().clone();
        chunk_imported_assets(&out.assets, &file_urls)
    };
    let chunks: Vec<WorkerChunkRow> = out
        .assets
        .iter()
        .filter_map(|asset| match asset {
            rolldown_common::Output::Chunk(chunk) => Some(WorkerChunkRow {
                file: chunk.filename.to_string(),
                name: chunk.name.to_string(),
                src: chunk_source_key(chunk.facade_module_id.as_ref().map(|f| f.as_ref()), root),
                is_entry: chunk.is_entry,
                is_dynamic_entry: chunk.is_dynamic_entry,
                imports: chunk.imports.iter().map(|i| i.to_string()).collect(),
                dynamic_imports: chunk
                    .dynamic_imports
                    .iter()
                    .map(|i| i.to_string())
                    .collect(),
                assets: imported_assets
                    .get(chunk.filename.as_str())
                    .cloned()
                    .unwrap_or_default(),
            }),
            rolldown_common::Output::Asset(_) => None,
        })
        .collect();
    let mut entry = None;
    let mut files = Vec::new();
    for asset in out.assets {
        match asset {
            rolldown_common::Output::Chunk(chunk) if chunk.is_entry && entry.is_none() => {
                entry = Some((chunk.filename.to_string(), chunk.code.clone()));
            }
            rolldown_common::Output::Chunk(chunk) => {
                files.push((
                    chunk.filename.to_string(),
                    rolldown_common::StrOrBytes::Str(chunk.code.clone()),
                ));
            }
            rolldown_common::Output::Asset(a) => {
                files.push((a.filename.to_string(), a.source.clone()));
            }
        }
    }
    let (entry_file, entry_code) =
        entry.ok_or_else(|| anyhow::anyhow!("the worker bundle of {file} has no entry chunk"))?;
    Ok(WorkerBuilt {
        entry_file,
        entry_code,
        files,
        chunks,
    })
}

/// The manifest's `_worker_<file>` rows, as Vite's worker cache adds them
/// after the sorted rows (`getChunkManifest`): for each `?worker` bundle
/// whose entry the output holds (a dead one's left with its importer), in
/// the order the bundles were first imported, a row per chunk of the bundle
/// that is in the output, its imports named by their `_worker_` keys.
fn worker_manifest_rows(
    bundles: &WorkerBundles,
    written: &std::collections::HashSet<&str>,
    emitted_names: impl Fn(&str) -> bool,
) -> Vec<(String, serde_json::Value)> {
    let bundles = bundles.lock().unwrap();
    let mut slots: Vec<&WorkerSlot> = bundles.values().collect();
    slots.sort_by_key(|slot| slot.order);
    let mut rows = Vec::new();
    for slot in slots {
        let Some(outcome) = slot.bundle.get() else {
            continue;
        };
        let built = &outcome.built;
        if outcome.reference.is_none() || !emitted_names(&built.entry_file) {
            continue;
        }
        let keys: std::collections::HashMap<&str, String> = built
            .chunks
            .iter()
            .map(|c| (c.file.as_str(), format!("_worker_{}", c.file)))
            .collect();
        let remap = |files: &[String]| -> Vec<serde_json::Value> {
            files
                .iter()
                .filter_map(|f| keys.get(f.as_str()).map(|k| k.as_str().into()))
                .collect()
        };
        for chunk in &built.chunks {
            if !written.contains(chunk.file.as_str()) {
                continue;
            }
            let mut row = serde_json::Map::new();
            if let Some(src) = &chunk.src {
                row.insert("src".into(), src.clone().into());
            }
            row.insert("file".into(), chunk.file.clone().into());
            if !chunk.assets.is_empty() {
                row.insert("assets".into(), chunk.assets.clone().into());
            }
            row.insert("isWorkerEntry".into(), chunk.is_entry.into());
            row.insert("name".into(), chunk.name.clone().into());
            row.insert("isDynamicEntry".into(), chunk.is_dynamic_entry.into());
            row.insert("isWorker".into(), true.into());
            let imports = remap(&chunk.imports);
            if !imports.is_empty() {
                row.insert("imports".into(), imports.into());
            }
            let dynamic = remap(&chunk.dynamic_imports);
            if !dynamic.is_empty() {
                row.insert("dynamicImports".into(), dynamic.into());
            }
            rows.push((
                keys[chunk.file.as_str()].clone(),
                serde_json::Value::Object(row),
            ));
        }
    }
    rows
}

/// The `import.meta.glob` / variable dynamic import expansions oj applies
/// in the transform hook, after the `new URL(.., import.meta.url)` rewrite
/// ([`OjCssPlugin::rewrite_import_meta_urls`]). `None` when the module
/// comes out byte-identical: the dynamic-import expander returns a copy of
/// its input when nothing matched (a plain `import("./x")`), and handing
/// that copy to rolldown as `Some(code)` makes it push
/// `SourcemapChainElement::Omitted`, which empties the module's mappings when
/// `build.sourcemap` is on.
#[cfg(test)]
fn expand_import_meta(
    id: &str,
    code: &str,
    root: &Path,
    alias: &[(String, String)],
) -> Option<String> {
    expand_import_meta_with(id, code, root, alias, None)
}

/// [`expand_import_meta`] with the resolver whose tsconfig `paths` an
/// `import.meta.glob` pattern's static prefix maps through, as Vite's
/// resolve plugin maps a glob under `resolve.tsconfigPaths` (after the
/// aliases; a variable dynamic import gets no such mapping).
fn expand_import_meta_with(
    id: &str,
    code: &str,
    root: &Path,
    alias: &[(String, String)],
    paths: Option<&oj_resolver::OjResolver>,
) -> Option<String> {
    let has_glob = code.contains("import.meta.glob");
    // Vite's dynamicImportVarsOptions.exclude defaults to node_modules.
    let has_dynamic = oj_compiler::glob::has_dynamic_import(code) && !id.contains("/node_modules/");
    if !has_glob && !has_dynamic {
        return None;
    }
    let path = Path::new(id);
    // At least one expander runs past the gate above, so plain Strings and one
    // final changed-check state the invariant (a Cow's borrowed arm here would
    // be unreachable and could mask a future edit that makes it reachable).
    let mut expanded = code.to_string();
    // Vite's dynamic-import-vars runs ahead of import-glob: the glob call it
    // writes for a variable import is expanded below.
    if has_dynamic {
        expanded = oj_compiler::glob::expand_dynamic_import_vars_vite_source_aliased(
            &expanded,
            path,
            &|spec: &str| oj_compiler::glob::string_alias(alias, spec),
        );
    }
    let has_glob = has_glob || expanded.contains("import.meta.glob");
    if has_glob {
        let alias = |spec: &str| {
            oj_compiler::glob::string_alias(alias, spec)
                .or_else(|| paths.and_then(|resolver| resolver.glob_mapped(path, spec)))
        };
        // Vite's transformGlobImport text (`/* #__PURE__ */ Object.assign({...})`,
        // the eager bindings), as the Start build writes it; a call the
        // text-for-text expander cannot take (an argument that is no static
        // value) falls back to the AST expander, which leaves it as written.
        let mut scopes = Vec::new();
        expanded = match oj_compiler::meta_glob::transform_glob(
            &expanded,
            path,
            root,
            &alias,
            &mut scopes,
        ) {
            Ok(out) => out,
            Err(_) => oj_compiler::glob::expand_source_aliased(&expanded, path, Some(root), &alias),
        };
    }
    if expanded != code {
        Some(expanded)
    } else {
        None
    }
}

impl OjCssPlugin {
    /// The plugin a worker's own bundle runs (Vite's bundleWorkerEntry builds
    /// a worker under the app's resolved config with `worker.plugins` alone):
    /// this one's settings with no app plugin host, under `chain` (the
    /// entries this bundle is nested in, the worker's own last).
    fn worker_nested(&self, chain: Arc<Vec<String>>) -> OjCssPlugin {
        // The worker's sheets are named under its assetsDir as Vite's
        // bundleWorkerEntry names every asset (`assets/[name]-[hash].[ext]`,
        // the app's `assetFileNames` notwithstanding), into the same outDir.
        let out_dir = self
            .url_sheets
            .as_ref()
            .or(self.chunk_css_hashing.as_ref())
            .map(|(dir, _)| dir.clone());
        let sheet_names = out_dir.map(|dir| {
            (
                dir,
                oj_config::assets_dir_path(
                    self.worker
                        .as_ref()
                        .map_or("assets", |o| o.assets_dir.as_str()),
                    "[name]-[hash][extname]",
                ),
            )
        });
        OjCssPlugin {
            collected: Arc::new(Mutex::new(Vec::new())),
            root: self.root.clone(),
            routes_id: self.routes_id.clone(),
            has_postcss: self.has_postcss,
            client: true,
            inline_limit: self.inline_limit,
            host: None,
            css_transform_enabled: Arc::new(tokio::sync::OnceCell::new()),
            css: self.css.clone(),
            json: self
                .worker
                .as_ref()
                .map(|w| oj_config::json_options(&w.config))
                .unwrap_or_default(),
            glob_paths: None,
            html_inline: Arc::new(Mutex::new(std::collections::HashMap::new())),
            worker: self.worker.clone(),
            resolve: self.resolve.clone(),
            worker_bundles: Arc::clone(&self.worker_bundles),
            worker_chain: chain,
            base: self.base.clone(),
            urls: Arc::clone(&self.urls),
            pages: Default::default(),
            chunk_css_hashing: sheet_names.clone(),
            url_sheets: sheet_names,
            sheet_registry: Some(Arc::new(Mutex::new(SheetRegistry::default()))),
            url_postfixes: Default::default(),
            file_url_assets: Default::default(),
            emit: None,
            sheets_record: None,
            rendered: Default::default(),
        }
    }

    /// `build.assetsInlineLimit` for `file`: the number, or (the config
    /// named a function) its verdict asked of the plugin host, Vite's default
    /// where no host can be asked.
    async fn inline_limit_for(&self, file: &Path) -> anyhow::Result<InlineLimit> {
        let has_fn = self.worker.as_ref().is_some_and(|w| {
            w.config
                .build
                .as_ref()
                .and_then(|b| b.assets_inline_limit_fn)
                == Some(true)
        });
        if !has_fn {
            return Ok(InlineLimit::Bytes(self.inline_limit));
        }
        let Some(host) = &self.host else {
            return Ok(InlineLimit::Bytes(4096));
        };
        let env = if self.client { "client" } else { "ssr" };
        match host
            .assets_inline_limit(env, file)
            .await
            .map_err(|e| anyhow::anyhow!(e))?
        {
            Ok(decided) => Ok(InlineLimit::Decided(decided)),
            Err(limit) => Ok(InlineLimit::Bytes(limit)),
        }
    }

    /// vite:asset's shouldInline inputs for the module `id` importing a
    /// file with `query` (its `?`-less query string).
    fn inline_rule(
        &self,
        ctx: &PluginContext,
        id: &str,
        query: &str,
        limit: InlineLimit,
    ) -> InlineRule {
        InlineRule {
            no_inline: query_has_word(query, "no-inline"),
            inline: query_has_word(query, "inline"),
            // A library build inlines every asset (`inline_limit` is set to
            // u64::MAX for one).
            lib: self.inline_limit == u64::MAX,
            is_entry: ctx.get_module_info(id).is_some_and(|m| m.is_entry),
            limit,
        }
    }

    /// Records that `module` imported the worker bundle `key` (Vite's
    /// recordWorkerReference) and returns the bundle's cell, made on first use.
    fn worker_slot(
        &self,
        key: WorkerKey,
        module: &str,
    ) -> Arc<tokio::sync::OnceCell<Arc<WorkerOutcome>>> {
        let mut bundles = self.worker_bundles.lock().unwrap();
        let order = bundles.len();
        let slot = bundles.entry(key).or_insert_with(|| WorkerSlot {
            order,
            ..Default::default()
        });
        if !slot.referencing.iter().any(|m| m == module) {
            slot.referencing.push(module.to_string());
        }
        Arc::clone(&slot.bundle)
    }

    /// See [`Plugin::generate_bundle`]: this bundle's worker bundles (the
    /// ones keyed by its own chain), each live while a module that imported
    /// it is in a chunk. A dead bundle's entry leaves the output (unless a
    /// live bundle has the same file); a live bundle's other files join it,
    /// each once, unless the bundle already holds the same bytes under that
    /// name.
    fn emit_live_worker_files(
        &self,
        ctx: &PluginContext,
        bundle: &mut Vec<rolldown_common::Output>,
    ) -> rolldown_plugin::HookNoopReturn {
        use rolldown_common::Output;
        let bundles: Vec<(Vec<String>, Arc<WorkerOutcome>)> = self
            .worker_bundles
            .lock()
            .unwrap()
            .iter()
            .filter(|((_, chain), _)| *chain == self.worker_chain)
            .filter_map(|(_, slot)| {
                slot.bundle
                    .get()
                    .map(|outcome| (slot.referencing.clone(), Arc::clone(outcome)))
            })
            .collect();
        if bundles.is_empty() {
            return Ok(());
        }
        let live_modules: std::collections::HashSet<String> = bundle
            .iter()
            .filter_map(|out| match out {
                Output::Chunk(chunk) => Some(chunk),
                Output::Asset(_) => None,
            })
            .flat_map(|chunk| chunk.module_ids.iter().map(|m| m.to_string()))
            .collect();
        let is_live = |referencing: &[String]| {
            referencing
                .iter()
                .any(|module| live_modules.contains(module.as_str()))
        };
        let live_files: std::collections::HashSet<&str> = bundles
            .iter()
            .filter(|(referencing, _)| is_live(referencing))
            .flat_map(|(_, outcome)| {
                outcome
                    .built
                    .files
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .chain(
                        outcome
                            .reference
                            .as_ref()
                            .map(|_| outcome.built.entry_file.as_str()),
                    )
            })
            .collect();
        for (referencing, outcome) in &bundles {
            if is_live(referencing) {
                continue;
            }
            let Some(reference) = &outcome.reference else {
                continue;
            };
            let Ok(entry) = ctx.get_file_name(reference) else {
                continue;
            };
            if !live_files.contains(entry.as_str()) {
                bundle.retain(|out| out.filename() != entry.as_str());
            }
        }
        let mut emitted: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (referencing, outcome) in &bundles {
            if !is_live(referencing) {
                continue;
            }
            for (name, source) in &outcome.built.files {
                if !emitted.insert(name.as_str()) {
                    continue;
                }
                let same = bundle
                    .iter()
                    .find(|out| out.filename() == name.as_str())
                    .is_some_and(|out| match out {
                        Output::Chunk(chunk) => chunk.code.as_bytes() == source.as_bytes(),
                        Output::Asset(asset) => asset.source.as_bytes() == source.as_bytes(),
                    });
                if same {
                    continue;
                }
                bundle.push(Output::Asset(Arc::new(rolldown_common::OutputAsset {
                    names: vec![],
                    original_file_names: vec![],
                    filename: name.as_str().into(),
                    source: source.clone(),
                })));
            }
        }
        Ok(())
    }

    /// Vite's worker-import-meta-url and asset-import-meta-url plugins, which
    /// run on a client module ahead of the dynamic-import and glob passes:
    /// each `new URL(file, import.meta.url)` is rewritten in place to the
    /// file's built URL, `new URL(<url>, '' + import.meta.url)` (the `'' +`
    /// keeps rolldown's own `new URL` rewrite off it); a `new Worker(new
    /// URL(...))` bundles the worker as its own entry and adds
    /// `/* @vite-ignore */`, or is `self.location.href` for a worker naming
    /// itself; a template URL with substitutions becomes the eager `?url`
    /// glob lookup the glob pass expands; a `/public` file is its URL under
    /// the base; a file that is not there stays as its own text, with Vite's
    /// warning; a `data:` URL is left alone. None when nothing changed; an
    /// error for what Vite rejects (a template worker URL).
    async fn rewrite_import_meta_urls(
        &self,
        ctx: &PluginContext,
        id: &str,
        code: &str,
    ) -> anyhow::Result<Option<String>> {
        use oj_compiler::meta_glob::{MetaUrlKind, MetaUrlTarget};
        if !self.client || id.starts_with('\0') || !code.contains("import.meta.url") {
            return Ok(None);
        }
        let sites = oj_compiler::meta_glob::scan_import_meta_urls(code, id)
            .map_err(|e| anyhow::anyhow!("{id}: {e}"))?;
        if sites.is_empty() {
            return Ok(None);
        }
        let module_path = Path::new(id.split('?').next().unwrap_or(id));
        let dir = module_path.parent().unwrap_or(&self.root);
        let public_dir = &self.resolve.public_dir;
        // A worker's options must be static (Vite reads the worker type off
        // them); checked once per site on the literal-stripped code.
        let clean = sites
            .iter()
            .any(|s| matches!(s.kind, MetaUrlKind::Worker { .. }))
            .then(|| oj_compiler::meta_glob::strip_literals(code));
        let mut targets = Vec::with_capacity(sites.len());
        for site in &sites {
            let (spec, postfix) = match &site.kind {
                MetaUrlKind::Template { .. } => {
                    targets.push(MetaUrlTarget::Unresolved);
                    continue;
                }
                MetaUrlKind::Worker { file, postfix, .. } => {
                    if let Some(clean) = &clean {
                        check_worker_options(code, clean, site.end)
                            .map_err(|e| anyhow::anyhow!("{id}: {e}"))?;
                    }
                    (file.as_str(), postfix.as_str())
                }
                MetaUrlKind::Asset { file, postfix } => (file.as_str(), postfix.as_str()),
            };
            if oj_compiler::meta_glob::has_scheme(spec) {
                targets.push(MetaUrlTarget::Unresolved);
                continue;
            }
            // The file: a relative URL from the module's directory; a
            // root-absolute one from the root, else the public dir; a bare
            // one through the aliases, else relative (Vite's resolver here
            // prefers relative).
            let candidate = if let Some(rest) = spec.strip_prefix('/') {
                let from_root = self.root.join(rest);
                if from_root.is_file() {
                    from_root
                } else {
                    public_file(public_dir, rest).unwrap_or(from_root)
                }
            } else if spec.starts_with('.') {
                dir.join(spec)
            } else {
                match oj_compiler::glob::string_alias(&self.resolve.alias, spec) {
                    Some(aliased) if Path::new(&aliased).is_absolute() => PathBuf::from(aliased),
                    Some(aliased) => dir.join(aliased),
                    None => dir.join(spec),
                }
            };
            let candidate = normalize_path(&candidate);
            if !candidate.is_file() {
                // Vite's warning (a public URL naming no file included),
                // and the URL's own text for the browser to resolve.
                build_warning(format!(
                    "\n{} doesn't exist at build time, it will remain unchanged to be resolved at runtime. If this is intended, you can use the /* @vite-ignore */ comment to suppress this warning.",
                    &code[site.start..site.end]
                ));
                targets.push(MetaUrlTarget::Expr(json_str(&format!("{spec}{postfix}"))));
                continue;
            }
            let file = candidate.to_string_lossy().into_owned();
            let target = match &site.kind {
                MetaUrlKind::Worker { .. } => {
                    if self.worker_chain.last() == Some(&file) {
                        MetaUrlTarget::SelfWorker
                    } else {
                        if self.worker_chain.contains(&file) {
                            let names: Vec<String> = self
                                .worker_chain
                                .iter()
                                .map(String::as_str)
                                .chain([file.as_str()])
                                .map(|w| {
                                    Path::new(w).strip_prefix(&self.root).map_or_else(
                                        |_| w.to_string(),
                                        |r| r.to_string_lossy().replace('\\', "/"),
                                    )
                                })
                                .collect();
                            bail!(
                                "Circular worker imports detected. Vite does not support it. Import chain: {}",
                                names.join(" -> ")
                            );
                        }
                        let mut chain = (*self.worker_chain).clone();
                        chain.push(file.clone());
                        let nested = self.worker_nested(Arc::new(chain));
                        let cell =
                            self.worker_slot((file.clone(), Arc::clone(&self.worker_chain)), id);
                        let outcome = cell
                            .get_or_try_init(|| {
                                bundle_worker_entry(
                                    ctx,
                                    &self.root,
                                    &file,
                                    self.worker.as_ref(),
                                    nested,
                                )
                            })
                            .await?;
                        let reference = outcome.reference.as_deref().ok_or_else(|| {
                            anyhow::anyhow!("the worker {file} has no entry file")
                        })?;
                        MetaUrlTarget::Expr(format!("import.meta.ROLLUP_FILE_URL_{reference}"))
                    }
                }
                MetaUrlKind::Asset { .. } => {
                    // The URL's query decides inlining and rides along
                    // (Vite hands fileToUrl the file with its `?query`:
                    // `?url` stays, only `no-inline` leaves), the fragment
                    // too.
                    let query = postfix
                        .strip_prefix('?')
                        .map_or("", |q| q.split('#').next().unwrap_or(""));
                    let limit = self.inline_limit_for(&candidate).await?;
                    let rule = self.inline_rule(ctx, id, query, limit);
                    if let Ok(rest) = candidate.strip_prefix(public_dir) {
                        let rest = rest.to_string_lossy().replace('\\', "/");
                        if rule.inline {
                            MetaUrlTarget::Expr(public_file_inline_expr(
                                ctx, &self.root, public_dir, &rest, rule,
                            )?)
                        } else {
                            MetaUrlTarget::Expr(public_url_expr(
                                public_dir,
                                &format!("{rest}{postfix}"),
                                &self.base,
                                true,
                                self.urls.renders(),
                            )?)
                        }
                    } else {
                        let bytes = std::fs::read(&candidate)
                            .map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                        let with_query = if query.is_empty() {
                            String::new()
                        } else {
                            strip_no_inline_query(&format!("?{query}"))
                        };
                        MetaUrlTarget::Expr(
                            asset_url_expr(
                                ctx,
                                &self.root,
                                &file,
                                bytes,
                                rule,
                                &format!(
                                    "{with_query}{}",
                                    postfix.find('#').map_or("", |i| &postfix[i..])
                                ),
                                Some(&self.url_postfixes),
                                false,
                            )?
                            .expr(),
                        )
                    }
                }
                MetaUrlKind::Template { .. } => unreachable!("handled above"),
            };
            targets.push(target);
        }
        let out = oj_compiler::meta_glob::apply_import_meta_urls(code, &sites, &targets);
        Ok((out != code).then_some(out))
    }

    /// The sheet of a chunk being rendered, as vite:css-post's renderChunk
    /// emits it: its CSS modules' sheets finished as one, named by content
    /// under the build's registry (a sheet of bytes another chunk's sheet
    /// already has takes that one's name). None when no module of the chunk
    /// has CSS, or the sheet finished empty (Vite emits one then for a CSS
    /// entry alone, which the bundle pass handles). Rendered once per chunk:
    /// augmentChunkHash and renderChunk both ask, in either order.
    fn rendered_sheet(
        &self,
        ctx: &PluginContext,
        chunk: &rolldown_common::RollupRenderedChunk,
    ) -> Option<Arc<ChunkStylesheet>> {
        let (out_dir, asset_names) = self.chunk_css_hashing.as_ref()?;
        if let Some(sheet) = self.rendered.lock().unwrap().get(chunk.filename.as_str()) {
            return sheet.clone();
        }
        let sheet = self
            .render_sheet(ctx, chunk, out_dir, asset_names)
            .map(Arc::new);
        self.rendered
            .lock()
            .unwrap()
            .insert(chunk.filename.to_string(), sheet.clone());
        sheet
    }

    /// [`Self::rendered_sheet`]'s one pass: the sheets of the chunk's modules
    /// (every module is loaded by the time a chunk renders, so the collected
    /// set is complete) finished and named.
    fn render_sheet(
        &self,
        ctx: &PluginContext,
        chunk: &rolldown_common::RollupRenderedChunk,
        out_dir: &Path,
        asset_names: &str,
    ) -> Option<ChunkStylesheet> {
        let collected = self.collected.lock().unwrap().clone();
        let css_map: std::collections::HashMap<&str, &str> = collected
            .iter()
            .map(|(id, css)| (id.as_ref(), css.as_ref()))
            .collect();
        let opts = CssAssetOpts {
            inline_limit: self.inline_limit,
            asset_names: Some(asset_names),
            resolve: self.resolve.as_ref(),
            known_assets: None,
            url_base: None,
            urls: Some(&self.urls),
            host: None,
            emitter: None,
        };
        let mut sheet = chunk_stylesheet(
            &chunk_sheet_stem_of(
                &chunk.name,
                chunk.is_entry,
                chunk.facade_module_id.as_deref(),
            ),
            chunk.modules.keys.iter().map(|m| -> &str { m.as_ref() }),
            &css_map,
            &self.root,
            out_dir,
            &self.base,
            opts,
            &mut Vec::new(),
            &mut std::collections::HashMap::new(),
        )
        .ok()
        .flatten()?;
        if sheet.css.is_empty() {
            return None;
        }
        if let Some(registry) = &self.sheet_registry {
            let mut registry = registry.lock().unwrap();
            registry.resolve_url_refs(ctx);
            sheet.name = registry.name_for(&css_asset_hash(&sheet.css), sheet.name.clone());
        }
        Some(sheet)
    }
}

impl Plugin for OjCssPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:build")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId
            | rolldown_plugin::HookUsage::Load
            | rolldown_plugin::HookUsage::Transform
            | rolldown_plugin::HookUsage::RenderChunk
            | rolldown_plugin::HookUsage::ResolveFileUrl
            | rolldown_plugin::HookUsage::AugmentChunkHash
            | rolldown_plugin::HookUsage::GenerateBundle
    }

    /// Ahead of the app's plugins' generateBundle, as Vite's vite:worker
    /// (a core plugin) runs before them: they see the worker files in the
    /// bundle.
    fn generate_bundle_meta(&self) -> Option<rolldown_plugin::PluginHookMeta> {
        Some(rolldown_plugin::PluginHookMeta {
            order: Some(rolldown_plugin::PluginOrder::Pre),
        })
    }

    /// vite:worker's generateBundle: a worker bundle's files are written
    /// only while a module that imported it is in a chunk (an import rolldown
    /// tree-shook leaves no worker behind: the entry emitted when the import
    /// loaded leaves the bundle), and a file the bundle already has with the
    /// same bytes (an asset the app imports too) is not emitted again.
    fn generate_bundle(
        &self,
        ctx: &PluginContext,
        args: &mut rolldown_plugin::HookGenerateBundleArgs<'_>,
    ) -> impl std::future::Future<Output = rolldown_plugin::HookNoopReturn> + Send {
        let result = self.emit_live_worker_files(ctx, args.bundle);
        async move { result }
    }

    /// vite:css-post's augmentChunkHash: a chunk's hash also covers the name of
    /// the stylesheet it imports, so the chunk is renamed when only its CSS
    /// changes.
    fn augment_chunk_hash(
        &self,
        ctx: &PluginContext,
        chunk: Arc<rolldown_common::RollupRenderedChunk>,
    ) -> impl std::future::Future<Output = rolldown_plugin::HookAugmentChunkHashReturn> + Send {
        // The sheet renderChunk rendered for this chunk, else rendered here
        // (see `rendered_sheet`).
        let name = self
            .rendered_sheet(ctx, &chunk)
            .map(|sheet| sheet.name.clone());
        async move { Ok(name) }
    }

    /// vite:asset's resolveFileUrl: an emitted asset's URL in JS is
    /// `base + file` (a string), or under a relative base the chunk-relative
    /// runtime expression (toOutputFilePathInJS).
    fn resolve_file_url(
        &self,
        _ctx: &PluginContext,
        args: &rolldown_plugin::HookResolveFileUrlArgs<'_>,
    ) -> impl std::future::Future<Output = rolldown_plugin::HookResolveFileUrlReturn> + Send {
        self.file_url_assets
            .lock()
            .unwrap()
            .push((args.chunk_id.to_string(), args.file_name.to_string()));
        // The import's query and fragment follow the file (`big-HASH.png?v=1`).
        let metadata = args
            .url_id
            .and_then(|id| self.url_postfixes.lock().unwrap().get(id).cloned())
            .unwrap_or_default();
        // A file URL (a server build's wasm) resolves from the chunk whatever
        // the base.
        let code = if metadata.as_file_url {
            relative_url_mechanism(
                args.format,
                self.is_worker(),
                &relative_to_chunk(args.chunk_id, args.file_name),
            )
        } else {
            match self.built_url(
                &format!("{}{}", args.file_name, metadata.postfix),
                UrlKind::Asset,
                args.chunk_id,
                args.format,
            ) {
                BuiltUrl::Runtime(runtime) => runtime,
                BuiltUrl::Text(text) => json_str(&unescape_hash_placeholders(&text)),
            }
        };
        async move { Ok(Some(code)) }
    }

    /// vite:asset's renderChunk: public-file and file-URL markers become
    /// URLs (relative to the chunk under a relative base).
    fn render_chunk(
        &self,
        ctx: &PluginContext,
        args: &HookRenderChunkArgs<'_>,
    ) -> impl std::future::Future<Output = HookRenderChunkReturn> + Send {
        // vite:css-post's renderChunk emits the chunk's sheet: the bundle a
        // generateBundle hook sees lists it. oj writes the sheets after the
        // bundle, so the sheet is computed here for the hooks' bundle (and
        // named, see `rendered_sheet`).
        if let Some(record) = &self.sheets_record {
            if let Some(sheet) = self.rendered_sheet(ctx, &args.chunk) {
                let mut record = record.lock().unwrap();
                if !record.iter().any(|s| s.file == sheet.name) {
                    record.push(PlainChunkSheet {
                        modules: sheet
                            .sources
                            .iter()
                            .map(|id| PathBuf::from(id.split(['?', '#']).next().unwrap_or(id)))
                            .collect(),
                        file: sheet.name.clone(),
                        css: Arc::from(sheet.css.as_str()),
                    });
                }
            }
        }
        let out = self
            .render_asset_url_markers(
                ctx,
                &args.code,
                &args.chunk.filename,
                args.options.format,
                args.options.is_sourcemap_enabled(),
            )
            .map(|(code, map)| HookRenderChunkOutput {
                code,
                map: match map {
                    Some(map) => map.into(),
                    None => HookTransformOutputMap::Omitted,
                },
            });
        async move { Ok(out) }
    }

    fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> impl std::future::Future<Output = HookResolveIdReturn> + Send {
        let is_polyfill = args.specifier == MODULEPRELOAD_POLYFILL_SPEC;
        let is_dynamic_import_helper =
            args.specifier == oj_compiler::glob::DYNAMIC_IMPORT_HELPER_ID;
        let is_wasm_helper = args.specifier == WASM_HELPER_ID;
        let is_routes = args.specifier == "virtual:oj-routes";
        // Borrow, do not copy: the future lives as long as `args`, `ctx` and
        // `self` (`Pluginable::call_resolve_id` boxes it for them), so the
        // specifier and the settings are read in place.
        let routes_id = self.routes_id.as_str();
        let queried = asset_query(args.specifier);
        let importer = args.importer;
        // Vite's resolve plugin reads a root-absolute id (`/src/x`) as a file
        // under the root first; one not under it can be a public file. The
        // query rides along (`/vite.svg?url`, `/src/x.svg?raw`).
        let (spec_path, spec_query) = match args.specifier.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (args.specifier, None),
        };
        let root_absolute = spec_path
            .strip_prefix('/')
            .filter(|rest| !rest.starts_with('/') && !Path::new(spec_path).starts_with(&self.root));
        let root = &self.root;
        let public_dir = &self.resolve.public_dir;
        let html_proxy = args.specifier.contains("?html-proxy&index=").then(|| {
            let spec = args.specifier.strip_prefix("./").unwrap_or(args.specifier);
            if Path::new(spec).is_absolute() {
                spec.to_string()
            } else {
                self.root.join(spec).to_string_lossy().into_owned()
            }
        });
        // A page's `<script type="module" src>` (the html proxy imports it by
        // its absolute path) keeps its side effects under
        // `treeshake.moduleSideEffects: false`, as Vite's html plugin loads
        // it with `moduleSideEffects: true` (html.ts ~598).
        let page_script = args.importer.is_some_and(|i| i.ends_with(".html"))
            && Path::new(spec_path).is_absolute();
        let import_kind = args.kind;
        let written = args.specifier;
        async move {
            if page_script {
                let options = rolldown_plugin::PluginContextResolveOptions {
                    import_kind,
                    skip_self: true,
                    ..Default::default()
                };
                if let Ok(Ok(resolved)) = ctx.resolve(written, importer, Some(options)).await {
                    let mut out = HookResolveIdOutput::from_resolved_id(resolved);
                    out.side_effects = Some(rolldown_common::side_effects::HookSideEffects::True);
                    return Ok(Some(out));
                }
            }
            if is_dynamic_import_helper {
                return Ok(Some(HookResolveIdOutput::from_id(
                    oj_compiler::glob::DYNAMIC_IMPORT_HELPER_ID,
                )));
            }
            if is_wasm_helper {
                return Ok(Some(HookResolveIdOutput::from_id(WASM_HELPER_ID)));
            }
            if is_polyfill {
                return Ok(Some(HookResolveIdOutput::from_id(
                    MODULEPRELOAD_POLYFILL_ID,
                )));
            }
            if is_routes {
                return Ok(Some(HookResolveIdOutput::from_id(routes_id)));
            }
            if let Some(id) = html_proxy {
                return Ok(Some(HookResolveIdOutput::from_id(id)));
            }
            if let Some((base, query)) = queried {
                let mut custom = rolldown_plugin::CustomField::new();
                custom.insert(
                    crate::start_bundle::alias::QueriedImport,
                    written.to_string(),
                );
                let options = rolldown_plugin::PluginContextResolveOptions {
                    custom: Arc::new(custom),
                    ..Default::default()
                };
                if let Ok(Ok(resolved)) = ctx.resolve(base, importer, Some(options)).await {
                    let id = format!("{}?{query}", resolved.id.as_str());
                    return Ok(Some(HookResolveIdOutput::from_id(id)));
                }
            }
            // vite:asset's resolveId filter (`DEFAULT_ASSETS_RE`, `urlRE`): an
            // asset import keeps whatever query it has; the load reads it.
            if let (None, None, Some(query)) = (queried, root_absolute, spec_query) {
                let ext = Path::new(spec_path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                let is_asset =
                    oj_compiler::assets::is_asset_ext(ext) || query.split('&').any(|p| p == "url");
                if is_asset && asset_query_only(query) {
                    if let Ok(Ok(resolved)) = ctx.resolve(spec_path, importer, None).await {
                        return Ok(Some(HookResolveIdOutput::from_id(format!(
                            "{}?{query}",
                            resolved.id.as_str()
                        ))));
                    }
                }
            }
            if let Some(rest) = root_absolute {
                let with_query = |id: &str| match spec_query {
                    Some(q) => format!("{id}?{q}"),
                    None => id.to_string(),
                };
                let in_root = root.join(rest).to_string_lossy().into_owned();
                if let Ok(Ok(resolved)) = ctx.resolve(&in_root, importer, None).await {
                    // A page's `<script type="module" src>` keeps its side
                    // effects under `treeshake.moduleSideEffects: false`, as
                    // Vite's html plugin marks it (html.ts ~598).
                    let from_html = importer
                        .is_some_and(|i| i.ends_with(".html") || i.contains("?html-proxy&index="));
                    return Ok(Some(HookResolveIdOutput {
                        id: with_query(resolved.id.as_str()).into(),
                        side_effects: from_html
                            .then_some(rolldown_common::side_effects::HookSideEffects::True),
                        ..Default::default()
                    }));
                }
                // vite:asset's checkPublicFile: the file is served from the
                // public dir at its own URL, never bundled or hashed. Only an
                // asset type or a `?url` import is one (a public `/data.json`
                // stays unresolved); a worker query is not an asset import.
                let mut params = spec_query.into_iter().flat_map(|q| q.split('&'));
                let worker = params.clone().any(|p| p == "worker" || p == "sharedworker");
                let asset = params.any(|p| p == "url")
                    || Path::new(rest)
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(oj_compiler::assets::is_asset_ext)
                    || oj_compiler::assets::is_included_asset(
                        root,
                        &root.join(rest).to_string_lossy(),
                    );
                if asset && !worker && public_file(public_dir, rest).is_some() {
                    // The id is the URL itself, as vite:asset's resolveId
                    // answers (a chunk's module comment and map name it so).
                    let id = with_query(&format!("/{rest}"));
                    return Ok(Some(HookResolveIdOutput::from_id(id)));
                }
            }
            Ok(None)
        }
    }

    fn transform(
        &self,
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        // Borrow, do not copy: `Pluginable::call_transform` boxes this future for
        // the lifetime of `args`, so the source is probed in place.
        let id: &str = args.id;
        let code: &str = args.code;
        let json = *args.module_type == rolldown_common::ModuleType::Json;
        async move {
            if json {
                return vite_json_module_with(id, code, &self.json);
            }
            // Vite's order: the wasm helper's source-phase rewrite, the
            // import-meta-url plugins, then dynamic-import-vars, then
            // import-glob (which expands the glob a template URL became).
            let wasm = rewrite_wasm_source_phase(code);
            let code_for_urls = wasm.as_deref().unwrap_or(code);
            let urls = self
                .rewrite_import_meta_urls(&ctx, id, code_for_urls)
                .await?
                .or(wasm);
            let expanded = expand_import_meta_with(
                id,
                urls.as_deref().unwrap_or(code),
                &self.root,
                &self.resolve.alias,
                self.glob_paths.as_ref().map(|g| &*g.0),
            );
            Ok(expanded.or(urls).map(|out| {
                // The rewrites keep every line: a line map, as Vite's
                // native plugins return one (no map at all makes
                // rolldown drop the module's mappings).
                let map = oj_compiler::line_map(id, code, &out).into();
                rolldown_plugin::HookTransformOutput {
                    code: Some(out),
                    map,
                    ..Default::default()
                }
            }))
        }
    }

    fn load(
        &self,
        ctx: SharedLoadPluginContext,
        args: &HookLoadArgs<'_>,
    ) -> impl std::future::Future<Output = HookLoadReturn> + Send {
        // Borrow, do not copy: the future lives as long as `args` and `self`
        // (`Pluginable::call_load` boxes it for them), so the id and the
        // settings are read in place; most modules are not this plugin's.
        let id: &str = args.id;
        let collected = &self.collected;
        let root = &self.root;
        let routes_id = self.routes_id.as_str();
        let client = self.client;
        let inline_limit = self.inline_limit;
        let worker_chain = &self.worker_chain;
        let host = &self.host;
        let css_transform_enabled = &self.css_transform_enabled;
        let self_has_postcss = self.has_postcss;
        let css_cfg = &self.css;
        let css_resolve = &self.resolve;
        let html_inline = &self.html_inline;
        let worker = &self.worker;
        let base = self.base.as_str();
        let page = self.pages.get(id);
        let url_sheets = &self.url_sheets;
        let sheet_registry = &self.sheet_registry;
        let url_postfixes = &self.url_postfixes;
        let emit_state = &self.emit;
        let this = self;
        let load = async move {
            let emit = emit_state.as_deref().map(|e| (&ctx.inner, e));
            let js = |code: String| {
                Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(code),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    ..Default::default()
                }))
            };
            if let Some(proxy) = page {
                return js(proxy.clone());
            }
            if id == oj_compiler::glob::DYNAMIC_IMPORT_HELPER_ID {
                return js(oj_compiler::glob::DYNAMIC_IMPORT_HELPER_JS.to_string());
            }
            if id == WASM_HELPER_ID {
                return js(wasm_helper_js(!client));
            }
            if id == MODULEPRELOAD_POLYFILL_ID {
                // Vite's polyfill module comes with an empty map: a chunk's
                // map names the app's code, not the polyfill's.
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(vite_preload::MODULEPRELOAD_POLYFILL_JS),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    map: vite_asset_map(),
                    // The native polyfill plugin keeps the module whatever
                    // `treeshake.moduleSideEffects` says.
                    side_effects: Some(rolldown_common::side_effects::HookSideEffects::True),
                }));
            }
            // A public file's module: its URL as the id (the plain build, as
            // Vite), or under the `PUBLIC_FILE_ID` prefix (the Start bundles).
            let public_rest = id.strip_prefix(PUBLIC_FILE_ID).or_else(|| {
                let rest = id.strip_prefix('/')?;
                let path = rest.split('?').next().unwrap_or(rest);
                (!rest.starts_with('/')
                    && !Path::new(id).starts_with(root)
                    && public_file(&css_resolve.public_dir, path).is_some())
                .then_some(rest)
            });
            if let Some(rest) = public_rest {
                // `?inline` on a public file: the file itself goes through
                // the build's inlining rules (resolveBuiltAsset re-assigns
                // the id to the public file), emitted when too large.
                let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
                if asset_query_kind(query) == Some("inline") {
                    let file = public_file(&css_resolve.public_dir, path)
                        .ok_or_else(|| anyhow::anyhow!("public file /{path} is gone"))?;
                    let limit = this.inline_limit_for(&file).await?;
                    let rule = this.inline_rule(&ctx.inner, id, query, limit);
                    let expr = public_file_inline_expr(
                        &ctx.inner,
                        root,
                        &css_resolve.public_dir,
                        path,
                        rule,
                    )?;
                    return js(format!("export default {expr}"));
                }
                return public_file_module(
                    &css_resolve.public_dir,
                    rest,
                    base,
                    client,
                    self.urls.renders(),
                )
                .map(|code| {
                    Some(rolldown_plugin::HookLoadOutput {
                        code: arcstr::ArcStr::from(code),
                        module_type: Some(rolldown_common::ModuleType::Js),
                        map: None,
                        ..Default::default()
                    })
                });
            }
            if id.contains("?html-proxy&index=") {
                if let Some(body) = html_inline.lock().unwrap().get(id).cloned() {
                    return Ok(Some(rolldown_plugin::HookLoadOutput {
                        code: arcstr::ArcStr::from(body),
                        module_type: Some(rolldown_common::ModuleType::Js),
                        // Vite's html plugin keeps the module whatever
                        // `treeshake.moduleSideEffects` says (html.ts:
                        // `moduleSideEffects: true`).
                        side_effects: Some(rolldown_common::side_effects::HookSideEffects::True),
                        ..Default::default()
                    }));
                }
            }
            if let Some(file) = id.strip_suffix("?url") {
                if is_stylesheet_path(file) {
                    // vite:css rejects a CSS module's URL (its classes would
                    // never reach the importer).
                    if is_css_module_path(file) {
                        bail!(
                            "?url is not supported with CSS modules. (tried to import {})",
                            json_str(id)
                        );
                    }
                    // `import u from './a.scss?url'`: the URL of the COMPILED
                    // stylesheet, emitted as a `.css` asset (Vite css.ts), not the
                    // raw preprocessor source. Vite compiles it as
                    // `a.scss?transform-only`, the id its plugins see, a module
                    // the `?url` one imports and vite:css-post leaves empty.
                    let transform_only = format!("{file}?transform-only");
                    let out = compile_stylesheet(
                        root,
                        host,
                        css_transform_enabled,
                        self_has_postcss,
                        css_cfg,
                        css_resolve,
                        file,
                        &transform_only,
                        emit,
                    )
                    .await?;
                    let stem = std::path::Path::new(file)
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or("style");
                    // Finished and named like a chunk's stylesheet, as Vite's
                    // renderChunk emits it: the same sheet linked elsewhere is
                    // the same file.
                    let sheet = match url_sheets {
                        Some((out_dir, asset_names)) => chunk_stylesheet(
                            stem,
                            [file],
                            &std::collections::HashMap::from([(file, out.css.as_str())]),
                            root,
                            out_dir,
                            base,
                            CssAssetOpts {
                                inline_limit,
                                asset_names: Some(asset_names.as_str()),
                                resolve: css_resolve.as_ref(),
                                known_assets: None,
                                url_base: None,
                                urls: Some(&self.urls),
                                host: None,
                                emitter: None,
                            },
                            &mut Vec::new(),
                            &mut std::collections::HashMap::new(),
                        )?,
                        None => None,
                    };
                    // Emitted as css-post's renderChunk emits it (css.ts):
                    // `name` the `.css` asset name, `originalFileName` the
                    // sheet's path (cleanUrl(id)), the finished sheet with
                    // its hash marker as the source. So rolldown names it
                    // (one file with any other asset of the same bytes), its
                    // manifest row is keyed by that path and the importing
                    // chunk lists it in `assets`; the marker goes once the
                    // bundle is written (`strip_css_hash_markers`).
                    let (css, hash) = match sheet {
                        Some(sheet) => {
                            let hash = css_asset_hash(&sheet.css);
                            (vite_marked_css(sheet.css), Some(hash))
                        }
                        None => (out.css, None),
                    };
                    let reference = ctx
                        .emit_file(
                            rolldown_common::EmittedAsset {
                                name: Some(format!("{stem}.css")),
                                original_file_name: Some(file.to_string()),
                                source: rolldown_common::StrOrBytes::Str(css),
                                ..Default::default()
                            },
                            None,
                            None,
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    if let (Some(registry), Some(hash)) = (sheet_registry, hash) {
                        registry
                            .lock()
                            .unwrap()
                            .url_refs
                            .push((hash, reference.to_string()));
                    }
                    // Vite's `__VITE_CSS_URL__` marker: the URL is spliced
                    // into this string when the chunk renders (under a
                    // relative base `"" + new URL(..).href + ""`).
                    return Ok(Some(rolldown_plugin::HookLoadOutput {
                        code: arcstr::ArcStr::from(format!(
                            "import {};\nexport default \"{}\";",
                            serde_json::Value::String(transform_only),
                            file_url_placeholder(&reference, "")
                        )),
                        module_type: Some(rolldown_common::ModuleType::Js),
                        map: None,
                        ..Default::default()
                    }));
                }
                let bytes =
                    std::fs::read(file).map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                let limit = this.inline_limit_for(Path::new(file)).await?;
                let rule = this.inline_rule(&ctx.inner, id, "url", limit);
                let code =
                    emit_asset_module(&ctx.inner, root, file, bytes, rule, "", url_postfixes)?;
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(code),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    map: None,
                    ..Default::default()
                }));
            }
            if id
                .strip_suffix("?transform-only")
                .is_some_and(is_stylesheet_path)
            {
                // The module a `?url` stylesheet's imports: compiled with the
                // `?url` one, and empty, as vite:css-post leaves it.
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(""),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    side_effects: Some(rolldown_common::side_effects::HookSideEffects::NoTreeshake),
                    ..Default::default()
                }));
            }
            if let Some(file) = id.strip_suffix("?no-inline") {
                // `?no-inline`: the asset's URL, emitted as a file whatever its size.
                let bytes =
                    std::fs::read(file).map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                let limit = this.inline_limit_for(Path::new(file)).await?;
                let rule = this.inline_rule(&ctx.inner, id, "no-inline", limit);
                let code =
                    emit_asset_module(&ctx.inner, root, file, bytes, rule, "", url_postfixes)?;
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(code),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    map: None,
                    ..Default::default()
                }));
            }
            // Vite's wasm plugin (ahead of vite:asset): a `.wasm` imported as
            // a module (the WebAssembly ESM integration) is instantiated by
            // glue code, `?source` compiled to a `WebAssembly.Module`.
            if let Some(wasm) = wasm_module_kind(id) {
                let file = id.split('?').next().unwrap_or(id);
                let bytes =
                    std::fs::read(file).map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                let limit = this.inline_limit_for(Path::new(file)).await?;
                let rule = this.inline_rule(&ctx.inner, id, "", limit);
                let code = wasm_esm_module(
                    &ctx.inner,
                    root,
                    file,
                    &bytes,
                    wasm,
                    rule,
                    url_postfixes,
                    !client,
                )?;
                return js(code);
            }
            // vite:asset: an asset import with any other query (`./a.png?v=1`,
            // `./a.svg?no-inline&foo=bar`, `./a.png?url&x=1`) is the asset,
            // `url`, `inline` and `no-inline` read from the query and the rest
            // of it a postfix on the emitted file's URL.
            if let Some((file, query)) = id.split_once('?') {
                if asset_query_only(query) && is_build_asset(root, file) {
                    let bytes = std::fs::read(file)
                        .map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                    let limit = this.inline_limit_for(Path::new(file)).await?;
                    let rule = this.inline_rule(&ctx.inner, id, query, limit);
                    let code = emit_asset_module(
                        &ctx.inner,
                        root,
                        file,
                        bytes,
                        rule,
                        &asset_import_postfix(query),
                        url_postfixes,
                    )?;
                    return Ok(Some(rolldown_plugin::HookLoadOutput {
                        code: arcstr::ArcStr::from(code),
                        module_type: Some(rolldown_common::ModuleType::Js),
                        map: None,
                        ..Default::default()
                    }));
                }
            }
            // A plain `.svg` (no query) goes through the plugin transform chain
            // (vite-plugin-svgr) so it becomes a React component in the prod build
            // too, matching dev and Vite. Run the transform on the raw svg; if a
            // plugin componentizes it, emit JSX. An svg no plugin matches leaves the
            // markup unchanged and falls through to the asset pipeline below. The
            // transform hook skips `.svg` (it already ran here) to avoid running it
            // twice on the componentized output.
            if !id.contains('?') && id.ends_with(".svg") {
                if let Some(host) = &host {
                    let svg = std::fs::read_to_string(id)
                        .map_err(|e| anyhow::anyhow!("cannot read {id}: {e}"))?;
                    if let Ok(out) = host.transform(&svg, id, "{}").await.map(|t| t.code) {
                        if out != svg && !out.trim_start().starts_with('<') {
                            return Ok(Some(rolldown_plugin::HookLoadOutput {
                                code: arcstr::ArcStr::from(out),
                                module_type: Some(rolldown_common::ModuleType::Jsx),
                                ..Default::default()
                            }));
                        }
                    }
                }
            }
            if !id.contains('?') && is_build_asset(root, id) {
                let bytes =
                    std::fs::read(id).map_err(|e| anyhow::anyhow!("cannot read {id}: {e}"))?;
                let limit = this.inline_limit_for(Path::new(&id)).await?;
                let rule = this.inline_rule(&ctx.inner, id, "", limit);
                let code = emit_asset_module(&ctx.inner, root, id, bytes, rule, "", url_postfixes)?;
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(code),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    map: None,
                    ..Default::default()
                }));
            }
            if let Some(file) = id.strip_suffix("?init") {
                // Vite's wasm plugin: the module imports `initWasm` from the
                // helper and calls it with the file's URL (fileToUrl: a data
                // URL under the limit, else the emitted file, keyed by its
                // path under the root; a server build reads it next to the
                // chunk, as a file URL).
                let bytes =
                    std::fs::read(file).map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                let limit = this.inline_limit_for(Path::new(file)).await?;
                let rule = this.inline_rule(&ctx.inner, id, "", limit);
                let url_expr = asset_url_expr(
                    &ctx.inner,
                    root,
                    file,
                    bytes,
                    rule,
                    "",
                    Some(url_postfixes),
                    !client,
                )?
                .expr();
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(format!(
                        "\n  import {{ initWasm }} from \"{WASM_HELPER_ID}\"\n  export default opts => initWasm({url_expr}, opts)\n  "
                    )),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    ..Default::default()
                }));
            }
            if let Some(file) = id.strip_suffix("?raw") {
                let text = std::fs::read_to_string(file)
                    .map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(format!(
                        "export default {}",
                        serde_json::Value::String(text)
                    )),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    map: vite_asset_map(),
                    ..Default::default()
                }));
            }
            if let Some(file) = id.strip_suffix("?inline") {
                if is_stylesheet_path(file) {
                    // `import css from './a.css?inline'` is the compiled CSS text,
                    // as in dev and Vite, not a base64 data URI of the source.
                    let out = compile_stylesheet(
                        root,
                        host,
                        css_transform_enabled,
                        self_has_postcss,
                        css_cfg,
                        css_resolve,
                        file,
                        id,
                        emit,
                    )
                    .await?;
                    // Vite's url rewrite runs on an inline sheet too: a small
                    // `url()` asset becomes a data URL, a large one an
                    // emitted file (keyed by its path under the root, an
                    // asset of the importing chunk), its URL a marker this
                    // string gets when the chunk renders (`__VITE_ASSET__`);
                    // then css-post minifies it alone under `build.cssMinify`
                    // (minifyCSS with `inlined`: no trailing newline) and
                    // keeps it as compiled otherwise, at-rules where they are.
                    let emitter = |abs: &Path, data: &[u8], postfix: &str| -> Option<String> {
                        let name = abs.file_name()?.to_str()?.to_string();
                        let original = abs
                            .strip_prefix(root)
                            .ok()
                            .map(|p| p.to_string_lossy().replace('\\', "/"));
                        let reference = ctx
                            .inner
                            .emit_file(
                                rolldown_common::EmittedAsset {
                                    name: Some(name),
                                    original_file_name: original,
                                    source: rolldown_common::StrOrBytes::Bytes(data.to_vec()),
                                    ..Default::default()
                                },
                                None,
                                None,
                            )
                            .ok()?;
                        Some(file_url_placeholder(&reference, postfix))
                    };
                    let css = match url_sheets {
                        Some((out_dir, asset_names)) => rebase_css_urls(
                            &out.css,
                            std::path::Path::new(file).parent().unwrap_or(root),
                            out_dir,
                            base,
                            CssAssetOpts {
                                inline_limit,
                                asset_names: Some(asset_names.as_str()),
                                resolve: css_resolve.as_ref(),
                                known_assets: None,
                                url_base: None,
                                // Every url() becomes a marker the chunk
                                // renders, where the function is asked.
                                urls: None,
                                host: None,
                                emitter: Some(&emitter),
                            },
                            &mut Vec::new(),
                            &mut std::collections::HashMap::new(),
                        )
                        .into_owned(),
                        None => out.css,
                    };
                    let resolve = css_resolve.as_ref();
                    let css = if resolve.minify {
                        oj_css::minify_css(file, &css, resolve.targets, resolve.lightning)
                            .map_err(|e| anyhow::anyhow!(e))?
                            .trim_end()
                            .to_string()
                    } else {
                        css
                    };
                    return Ok(Some(rolldown_plugin::HookLoadOutput {
                        code: arcstr::ArcStr::from(format!(
                            "export default {}",
                            serde_json::Value::String(css)
                        )),
                        module_type: Some(rolldown_common::ModuleType::Js),
                        map: vite_asset_map(),
                        ..Default::default()
                    }));
                }
                let bytes =
                    std::fs::read(file).map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                let ext = std::path::Path::new(file)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                // vite:asset's assetToDataURL: an svg URL-encoded, the rest
                // base64.
                let url = if ext == "svg" {
                    svg_data_url(&String::from_utf8_lossy(&bytes))
                } else {
                    format!("data:{};base64,{}", asset_mime(ext), b64(&bytes))
                };
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(format!(
                        "export default {}",
                        serde_json::Value::String(url)
                    )),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    map: None,
                    ..Default::default()
                }));
            }
            if let Some(file) = id.strip_suffix("?react") {
                let svg = std::fs::read_to_string(file)
                    .map_err(|e| anyhow::anyhow!("cannot read {file}: {e}"))?;
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(oj_server::svgr::svg_to_component(&svg)),
                    module_type: Some(rolldown_common::ModuleType::Jsx),
                    ..Default::default()
                }));
            }
            if oj_server::sidecar::is_svelte(id) {
                let js = svelte_via_engine(root, std::path::Path::new(&id)).await?;
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(js),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    ..Default::default()
                }));
            }
            if let Some((file, ctor, inline, url)) = worker_id_parts(id) {
                // A worker naming itself (`new Worker(new URL('./self.js',
                // import.meta.url))`, `?worker&url` of its own file) is
                // `self.location.href` (worker.ts, workerImportMetaUrl.ts);
                // only a deeper cycle is an error.
                if worker_chain.last().map(String::as_str) == Some(file) {
                    let code = if url {
                        "export default self.location.href;".to_string()
                    } else {
                        format!(
                            "export default function WorkerWrapper(options) {{ return new {ctor}(self.location.href, {}); }}",
                            crate::start_bundle::assets::worker_type_option(worker_is_module(
                                worker.as_ref()
                            ))
                        )
                    };
                    return Ok(Some(rolldown_plugin::HookLoadOutput {
                        code: arcstr::ArcStr::from(code),
                        module_type: Some(rolldown_common::ModuleType::Js),
                        map: vite_asset_map(),
                        ..Default::default()
                    }));
                }
                if worker_chain.iter().any(|w| w == file) {
                    let names: Vec<String> = worker_chain
                        .iter()
                        .map(String::as_str)
                        .chain([file])
                        .map(|w| {
                            Path::new(w).strip_prefix(root).map_or_else(
                                |_| w.to_string(),
                                |r| r.to_string_lossy().replace('\\', "/"),
                            )
                        })
                        .collect();
                    bail!(
                        "Circular worker imports detected. Vite does not support it. Import chain: {}",
                        names.join(" -> ")
                    );
                }
                // The worker's own bundle runs oj's plugin too, so `?url`,
                // stylesheets and nested workers inside it behave as here.
                // Vite builds a worker with `worker.plugins` alone: the app's
                // own plugins never see its modules or stylesheets (the
                // bundle sets its own container).
                let mut chain = Vec::clone(worker_chain);
                chain.push(file.to_string());
                let nested = this.worker_nested(Arc::new(chain));
                if inline {
                    // `?worker&inline`: the worker's bundled code travels inside
                    // this chunk and starts from a Blob URL (data: URL fallback).
                    // Bundled once per entry and chain, as Vite caches it.
                    let cell =
                        this.worker_slot((format!("{file}\0inline"), Arc::clone(worker_chain)), id);
                    let outcome = cell
                        .get_or_try_init(|| {
                            bundle_worker_inline(root, file, worker.as_ref(), nested)
                        })
                        .await?;
                    let module = worker_is_module(worker.as_ref());
                    return Ok(Some(rolldown_plugin::HookLoadOutput {
                        code: arcstr::ArcStr::from(
                            crate::start_bundle::assets::inline_worker_module(
                                ctor == "SharedWorker",
                                &outcome.built.entry_code,
                                module,
                            ),
                        ),
                        module_type: Some(rolldown_common::ModuleType::Js),
                        map: vite_asset_map(),
                        ..Default::default()
                    }));
                }
                // The chain above this bundle is part of the key: it names the
                // bundle the worker's files are emitted into.
                let cell = this.worker_slot((file.to_string(), Arc::clone(worker_chain)), id);
                let outcome = cell
                    .get_or_try_init(|| {
                        bundle_worker_entry(&ctx, root, file, worker.as_ref(), nested)
                    })
                    .await?;
                let reference = outcome
                    .reference
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("the worker {file} has no entry file"))?;
                let code = if url {
                    // `?worker&url` (also what `new Worker(new URL(...))` becomes):
                    // the chunk's URL as a string.
                    format!("export default import.meta.ROLLUP_FILE_URL_{reference};")
                } else {
                    format!(
                        "export default function WorkerWrapper(options) {{ return new {ctor}(import.meta.ROLLUP_FILE_URL_{reference}, {}); }}",
                        crate::start_bundle::assets::worker_type_option(worker_is_module(
                            worker.as_ref()
                        ))
                    )
                };
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(code),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    map: vite_asset_map(),
                    ..Default::default()
                }));
            }
            let path = id.split('?').next().unwrap_or(id);
            if client && is_server_module_path(path) {
                let source = std::fs::read_to_string(path)
                    .map_err(|e| anyhow::anyhow!("cannot read {path}: {e}"))?;
                let url = match std::path::Path::new(path).strip_prefix(root) {
                    Ok(rel) => format!("/{}", rel.display()),
                    Err(_) => path.to_string(),
                };
                let stub = server_fn_prod_stub(
                    &oj_compiler::exports(&source, std::path::Path::new(path)),
                    &url,
                );
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(stub),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    ..Default::default()
                }));
            }
            if path == routes_id {
                return Ok(Some(rolldown_plugin::HookLoadOutput {
                    code: arcstr::ArcStr::from(oj_server::OJ_ROUTES_JS),
                    module_type: Some(rolldown_common::ModuleType::Js),
                    ..Default::default()
                }));
            }
            if !is_stylesheet_path(path) {
                return Ok(None);
            }
            let output = compile_stylesheet(
                root,
                host,
                css_transform_enabled,
                self_has_postcss,
                css_cfg,
                css_resolve,
                path,
                id,
                emit,
            )
            .await?;
            // A CSS module: the class map as default plus named exports per
            // identifier-safe class (Vite's dataToEsm with namedExports).
            let js = match &output.exports {
                Some(exports) => oj_css::css_modules_esm(exports),
                // A plain sheet is an empty module, as vite:css-post returns
                // one in a build (`export {}`); its chunk keeps it for its
                // side effect.
                None => "export {}".to_string(),
            };
            let is_module = output.exports.is_some();
            collected
                .lock()
                .unwrap()
                .push((Arc::from(path), Arc::from(output.css)));
            // A plain sheet's empty module stays in its chunk (css-post's
            // `no-treeshake`), so `module_ids` maps each stylesheet to the chunk
            // that imported it, split or not. A CSS module's class map is a
            // module like any other (css-post gives `modulesCode`
            // `moduleSideEffects: false`): unused, it and its sheet leave the
            // bundle.
            let side_effects =
                (!is_module).then_some(rolldown_common::side_effects::HookSideEffects::NoTreeshake);
            Ok(Some(rolldown_plugin::HookLoadOutput {
                code: arcstr::ArcStr::from(js),
                module_type: Some(rolldown_common::ModuleType::Js),
                side_effects,
                map: vite_asset_map(),
            }))
        };
        let plugin = self.name();
        async move {
            load.await
                .map_err(|e| oj_server::load_error::load_failed(plugin, id, e))
        }
    }
}

// The build's CSS engines: one lazily spawned in-process JS engine per kind,
// shared by every stylesheet of the build (including nested worker bundles).
// An `oj build` process works on a single app root, so caching per kind is
// caching per (root, kind).
static BUILD_TAILWIND: tokio::sync::OnceCell<Arc<oj_server::css_engine::CssEngine>> =
    tokio::sync::OnceCell::const_new();
static BUILD_PREPROCESS: tokio::sync::OnceCell<Arc<oj_server::css_engine::CssEngine>> =
    tokio::sync::OnceCell::const_new();
static BUILD_SVELTE: tokio::sync::OnceCell<Arc<oj_server::css_engine::CssEngine>> =
    tokio::sync::OnceCell::const_new();

/// Tailwind / PostCSS over `css` (the file's content as processed so far, not
/// re-read from disk).
async fn expand_css_via_engine(root: &Path, css_file: &Path, css: &str) -> anyhow::Result<String> {
    let engine = BUILD_TAILWIND
        .get_or_try_init(|| oj_server::css_engine::CssEngine::tailwind(root, None))
        .await?;
    engine
        .compile_path(css, css_file, serde_json::Value::Null, false)
        .await
        .map_err(|e| anyhow::anyhow!("tailwind/postcss failed for {}: {e}", css_file.display()))
}

async fn svelte_via_engine(root: &Path, file: &Path) -> anyhow::Result<String> {
    let engine = BUILD_SVELTE
        .get_or_try_init(|| oj_server::css_engine::CssEngine::svelte(root, None))
        .await?;
    let source = fs::read_to_string(file)?;
    engine
        .compile_path(&source, file, serde_json::Value::Null, false)
        .await
        .map_err(|e| anyhow::anyhow!("svelte compile failed for {}: {e}", file.display()))
}

async fn preprocess_via_engine(
    root: &Path,
    css_file: &Path,
    css: &str,
    options: serde_json::Value,
) -> anyhow::Result<String> {
    let engine = BUILD_PREPROCESS
        .get_or_try_init(|| oj_server::css_engine::CssEngine::preprocess(root, None))
        .await?;
    engine
        .compile_path(css, css_file, options, false)
        .await
        .map_err(|e| anyhow::anyhow!("css preprocess failed for {}: {e}", css_file.display()))
}

/// The plugins that open a bundle's list (the app's, a library's, the SSR
/// build's, a worker's): the one for `legacy.inconsistentCjsInterop` when
/// it is set, then the app's aliases. Vite's resolve plugin, which carries
/// the option, is in each of those bundles' lists too.
fn resolve_plugins(root: &Path, config: &oj_config::OjConfig) -> Vec<SharedPluginable> {
    let legacy = config
        .legacy
        .as_ref()
        .and_then(|legacy| legacy.inconsistent_cjs_interop)
        == Some(true);
    legacy
        .then(|| Pluginable::new_shared(LegacyCjsInteropPlugin))
        .into_iter()
        .chain(alias_plugin(root, config))
        .collect()
}

/// An [`oj_resolver::OjResolver`] for the glob patterns' tsconfig `paths`
/// (the resolver prints nothing of itself).
#[derive(Clone)]
struct GlobPathsResolver(Arc<oj_resolver::OjResolver>);

impl std::fmt::Debug for GlobPathsResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GlobPathsResolver")
    }
}

/// The resolver an `import.meta.glob` pattern maps through tsconfig `paths`
/// with ([`oj_resolver::OjResolver::glob_mapped`]): only a native mapping
/// (`resolve.tsconfigPaths`) answers a glob, as in Vite's resolve plugin.
fn glob_paths_resolver(
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
) -> Option<GlobPathsResolver> {
    let mode = oj_server::tsconfig_paths(config);
    if !matches!(
        mode,
        oj_resolver::TsconfigPaths::Native | oj_resolver::TsconfigPaths::PluginNative
    ) {
        return None;
    }
    build_resolver(root, config, env, mode).map(|r| GlobPathsResolver(Arc::new(r)))
}

/// rolldown's `builtin:vite-load-fallback` (Vite's loadFallbackPlugin), the
/// build's last load hook: an id with a `?query` or `#hash` no plugin
/// loaded (`./x.js?foo=bar`, `./y.js#frag`, a glob `query` with a key of
/// the app's own) reads the file the part before it names.
#[derive(Debug)]
pub(crate) struct ViteLoadFallback;

impl Plugin for ViteLoadFallback {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:vite-load-fallback")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::Load
    }

    async fn load(&self, ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        if rolldown_utils::dataurl::is_data_url(args.id) {
            return Ok(None);
        }
        let Some(index) = args.id.find(['?', '#']) else {
            return Ok(None);
        };
        let path = &args.id[..index];
        let Ok(code) = fs::read_to_string(path) else {
            return Ok(None);
        };
        ctx.add_watch_file(path);
        Ok(Some(HookLoadOutput {
            code: arcstr::ArcStr::from(code),
            ..Default::default()
        }))
    }
}

/// Vite's `legacy.inconsistentCjsInterop` in a build. rolldown reads a
/// CommonJS module flagged `__esModule` by its importer: one that is an ES
/// module to Node (by its extension or its package.json's `type`) gets
/// module.exports as the default import, any other the module's own
/// `default`. With the option Vite's resolve plugin leaves the package.json
/// out of every resolution it reports (rolldown_plugin_vite_resolve,
/// `package_json_path: (!legacy_inconsistent_cjs_interop).then(...)`), so no
/// module's package type is known and every importer is read the second
/// way. This plugin does the same to whatever the plugins after it and
/// rolldown's own resolver answer, keeping the package's `sideEffects`
/// verdict, which rolldown would otherwise read off that package.json.
#[derive(Debug)]
struct LegacyCjsInteropPlugin;

impl Plugin for LegacyCjsInteropPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:legacy-inconsistent-cjs-interop")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        let options = rolldown_plugin::PluginContextResolveOptions {
            import_kind: args.kind,
            is_entry: args.is_entry,
            skip_self: true,
            custom: Arc::clone(&args.custom),
            attributes: args.attributes.clone(),
        };
        let Ok(resolved) = ctx
            .resolve(args.specifier, args.importer, Some(options))
            .await?
        else {
            return Ok(None);
        };
        let side_effects = resolved.side_effects.or_else(|| {
            // The patterns are relative to the package's directory, by its
            // real path, as rolldown and Vite's resolve plugin test them.
            let package = resolved.package_json.as_ref()?;
            let relative = resolved.id.relative_path(package.realpath().parent()?);
            let verdict = package.check_side_effects_for(&relative.to_string_lossy())?;
            Some(if verdict {
                rolldown_common::side_effects::HookSideEffects::True
            } else {
                rolldown_common::side_effects::HookSideEffects::False
            })
        });
        Ok(Some(HookResolveIdOutput {
            id: resolved.id.as_arc_str().clone(),
            external: Some(resolved.external),
            normalize_external_id: resolved.normalize_external_id,
            side_effects,
            package_json_path: None,
            attributes: Some(resolved.attributes),
        }))
    }
}

/// `resolve.alias` as the bundle's first plugin, as Vite's alias plugin
/// runs ahead of every other resolver: the first entry that matches, in the
/// written order, rewrites the id, which then resolves through the rest
/// (tsconfig `paths` included) skipping it. rolldown's own `alias` option
/// would go after tsconfig `paths`. A `.`-led replacement is root-relative.
fn alias_plugin(root: &Path, config: &oj_config::OjConfig) -> Option<SharedPluginable> {
    use crate::start_bundle::alias::AppAliasPlugin;
    use crate::start_bundle::facts::{AliasEntry, AliasFind};
    let entries: Vec<AliasEntry> = oj_config::top_level_alias(config)
        .into_iter()
        .filter_map(|(find, replacement)| {
            let find = match oj_resolver::alias::regex_parts(&find) {
                Some((source, flags)) => {
                    let flags: String = flags
                        .chars()
                        .filter(|c| !matches!(c, 'g' | 'y' | 'd'))
                        .collect();
                    AliasFind::Regex(
                        rolldown_utils::js_regex::HybridRegex::with_flags(source, &flags).ok()?,
                    )
                }
                None => AliasFind::Exact(find),
            };
            Some(AliasEntry {
                find,
                replacement: if replacement.starts_with('.') {
                    root.join(&replacement).to_string_lossy().into_owned()
                } else {
                    replacement
                },
            })
        })
        .collect();
    (!entries.is_empty()).then(|| Pluginable::new_shared(AppAliasPlugin { entries }))
}

/// Vite's top-level `tsconfig` option, which Vite hands the build as
/// `rolldownOptions.tsconfig`; else rolldown's default (each file's own).
fn build_tsconfig(config: &oj_config::OjConfig) -> Option<rolldown_common::TsConfig> {
    oj_server::tsconfig_file(config).map(rolldown_common::TsConfig::Manual)
}

/// tsconfig `paths` as `vite build` applies them, after the app's plugins
/// where vite:resolve sits: plain resolution (packages first) for an id the
/// `paths` could map, unless vite-tsconfig-paths or `resolve.tsconfigPaths`
/// maps it; what that leaves goes to rolldown's own resolver, whose tsconfig
/// (on by default) maps it natively, as in Vite's build. The resolver takes
/// the bundle's own conditions, mainFields and extensions.
pub(crate) fn tsconfig_paths_plugin(
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
    worker: bool,
) -> Option<SharedPluginable> {
    tsconfig_paths_plugin_with(root, config, env, worker, None)
}

/// [`tsconfig_paths_plugin`] resolving packages under `conditions` (an
/// environment of its own, a Cloudflare worker's) instead of `env`'s.
pub(crate) fn tsconfig_paths_plugin_with(
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
    worker: bool,
    conditions: Option<Vec<String>>,
) -> Option<SharedPluginable> {
    let mut mode = oj_server::tsconfig_paths(config);
    // Vite builds a worker with `worker.plugins` alone: the app's
    // vite-tsconfig-paths never sees it, `resolve.tsconfigPaths` still does.
    if worker {
        mode = match mode {
            oj_resolver::TsconfigPaths::Plugin => oj_resolver::TsconfigPaths::Neither,
            oj_resolver::TsconfigPaths::PluginNative => oj_resolver::TsconfigPaths::Native,
            other => other,
        };
    }
    if !matches!(
        mode,
        oj_resolver::TsconfigPaths::Plugin
            | oj_resolver::TsconfigPaths::PluginNative
            | oj_resolver::TsconfigPaths::Neither
    ) {
        return None;
    }
    let resolver = build_resolver_with(root, config, env, mode, conditions)?;
    Some(Pluginable::new_shared(
        crate::start_bundle::alias::TsconfigPathsPlugin::new(resolver, true),
    ))
}

/// A bundle's `resolve.dedupe` step, after the app's plugins: an
/// environment's list, or the top-level one for a worker bundle (Vite's
/// worker resolve plugin takes the resolved config's).
pub(crate) fn dedupe_plugin(root: &Path, dedupe: Vec<String>) -> Option<SharedPluginable> {
    crate::start_bundle::alias::DedupePlugin::new(root, dedupe).map(Pluginable::new_shared)
}

/// A resolver with the build's own resolve settings for `env`: its
/// conditions (production), mainFields, extensions, aliases and tsconfig
/// `paths` mode.
fn build_resolver(
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
    mode: oj_resolver::TsconfigPaths,
) -> Option<oj_resolver::OjResolver> {
    build_resolver_with(root, config, env, mode, None)
}

fn build_resolver_with(
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
    mode: oj_resolver::TsconfigPaths,
    conditions: Option<Vec<String>>,
) -> Option<oj_resolver::OjResolver> {
    let resolve = rolldown_resolve(root, config, env)?;
    Some(oj_resolver::OjResolver::with_settings(
        root,
        oj_resolver::ResolveSettings {
            conditions: conditions.unwrap_or_else(|| build_conditions(config, env)),
            alias: oj_config::top_level_alias(config),
            dedupe: oj_config::environment_dedupe(config, env),
            extensions: resolve.extensions,
            main_fields: resolve.main_fields,
            preserve_symlinks: oj_config::resolve_preserve_symlinks(config),
            server: env == "ssr",
            tsconfig_paths: mode,
            tsconfig_file: oj_server::tsconfig_file(config),
        },
    ))
}

/// The plugins' `this.resolve` answers with the build's settings, as Vite's
/// plugin container resolves through vite:resolve with them (the app's
/// `resolve.tsconfigPaths` included). Unset, a bare resolver at the root
/// answers, blind to the config.
fn install_build_resolvers(
    host: &Option<Arc<PluginHost>>,
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
) {
    let Some(host) = host else {
        return;
    };
    let mode = oj_server::tsconfig_paths(config);
    let Some(client) = build_resolver(root, config, env, mode) else {
        return;
    };
    host.set_resolvers(oj_server::plugins::EnvResolvers {
        root: root.to_path_buf(),
        config: Arc::new(config.clone()),
        client: Arc::new(client),
        production: true,
        optimized_dep: Default::default(),
    });
}

/// The build's export conditions, `import`/`require`/`default` included
/// (rolldown's list leaves those to the import kind), for a production build.
fn build_conditions(config: &oj_config::OjConfig, env: &str) -> Vec<String> {
    build_conditions_for(config, env, true)
}

/// [`build_conditions`] with Vite's `development|production` placeholder
/// following `isProduction` (resolve.ts: `isProduction ? 'production' :
/// 'development'`), so a `--mode development` build takes a package's
/// `development` export.
fn build_conditions_for(
    config: &oj_config::OjConfig,
    env: &str,
    is_production: bool,
) -> Vec<String> {
    let dev = !is_production;
    if env == "ssr"
        && oj_config::ssr_runner_backed(config)
        && !oj_config::ssr_externals(config).webworker()
    {
        oj_config::node_server_conditions(config, dev)
    } else {
        oj_config::resolve_conditions_for(config, env, dev)
    }
}

/// Vite's DEFAULT_CLIENT_MAIN_FIELDS (constants.ts): `browser` first, as its
/// resolvePackageEntry walks them, then `module`, `jsnext:main`, `jsnext`.
fn vite_client_main_fields() -> Vec<String> {
    ["browser", "module", "jsnext:main", "jsnext"]
        .map(String::from)
        .to_vec()
}

/// `root` is unused: `resolve.alias` goes through `alias_plugin`, ahead of
/// tsconfig `paths`, not rolldown's `alias` option.
fn rolldown_resolve(
    root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
) -> Option<rolldown_common::ResolveOptions> {
    rolldown_resolve_for(root, config, env, true)
}

/// [`rolldown_resolve`] for a build whose `isProduction` is known (the
/// `development|production` condition follows it).
fn rolldown_resolve_for(
    _root: &Path,
    config: &oj_config::OjConfig,
    env: &str,
    is_production: bool,
) -> Option<rolldown_common::ResolveOptions> {
    // The same `resolve.*` the dev resolver honors, so a module that resolves in
    // dev (a custom extension, a mainFields order, an exports condition) also
    // resolves in the build. Vite's defaults stand in for what the config
    // leaves unset: its DEFAULT_EXTENSIONS (`.mjs` and `.js` ahead of the
    // TypeScript ones, where rolldown's own list tries `.tsx` first) and its
    // client mainFields.
    let extensions =
        Some(oj_config::resolve_extensions(config).unwrap_or_else(oj_resolver::default_extensions));
    // Vite's pkg.main fallback (entryPoint ||= data.main): rolldown walks the
    // list verbatim, so a Vite-shaped main-less list must get "main" appended
    // here too, or an import that resolves in dev fails in the build. The ssr
    // bundle takes the ssr environment's own list (environments never inherit
    // the top-level mainFields in Vite, and a resolved config carries the
    // CLIENT defaults there) and falls to Vite's server list — no `browser`.
    let main_fields = if env == "ssr" {
        Some(oj_resolver::with_main_fallback(
            oj_config::ssr_resolve_main_fields(config)
                .unwrap_or_else(oj_resolver::default_server_main_fields),
        ))
    } else {
        Some(oj_resolver::with_main_fallback(
            oj_config::resolve_main_fields(config).unwrap_or_else(vite_client_main_fields),
        ))
    };
    // Vite applies a package's `browser` field map only when `mainFields`
    // names `browser` (resolve.ts: `options.mainFields.includes('browser')`);
    // rolldown's resolver would apply it for every browser-platform build.
    let alias_fields = Some(
        main_fields
            .as_ref()
            .is_some_and(|fields| fields.iter().any(|f| f == "browser"))
            .then(|| vec!["browser".to_string()])
            .into_iter()
            .collect::<Vec<_>>(),
    );
    // Conditions are always explicit: Vite resolves a build with `production`
    // (its `development|production` default), and the dev server passes the
    // same list, so a dep with a `development` export never differs between
    // dev and build. Same source selection as every other Node-executing
    // consumer: a runner-backed ssr environment's list describes the plugin's
    // runtime (workerd), and this generic server bundle executes under Node,
    // so it takes Vite's Node server semantics instead of the foreign list —
    // unless `ssr.target: "webworker"` says this ssr bundle itself targets a
    // worker runtime: it never executes under Node then, and Node conditions
    // would pick the wrong entries, so the environment's own list stands.
    let condition_names = Some(oj_resolver::rolldown_conditions(build_conditions_for(
        config,
        env,
        is_production,
    )));
    let symlinks = config
        .resolve
        .as_ref()
        .and_then(|r| r.preserve_symlinks)
        .map(|preserve| !preserve);
    Some(rolldown_common::ResolveOptions {
        extensions,
        main_fields,
        alias_fields,
        condition_names,
        symlinks,
        // `.js` -> `.ts` remap for every fs path (aliases included), as in dev.
        extension_alias: Some(oj_resolver::default_extension_alias()),
        ..Default::default()
    })
}

fn is_server_module_path(path: &str) -> bool {
    [".server.ts", ".server.tsx", ".server.js", ".server.jsx"]
        .iter()
        .any(|s| path.ends_with(s))
}

fn server_fn_prod_stub(exports: &[String], url: &str) -> String {
    let mut out = String::from(
        "const __ojCall = (m, n, a) => fetch(\"/__oj_fn\", { method: \"POST\", \
         headers: { \"content-type\": \"application/json\" }, \
         body: JSON.stringify({ module: m, name: n, args: a }) })\
         .then((r) => { if (!r.ok) throw new Error(\"oj server fn \" + n + \": \" + r.status); return r.json(); });\n",
    );
    for name in exports {
        if name == "default" {
            out.push_str(&format!(
                "export default (...a) => __ojCall({url:?}, \"default\", a);\n"
            ));
        } else {
            out.push_str(&format!(
                "export const {name} = (...a) => __ojCall({url:?}, {name:?}, a);\n"
            ));
        }
    }
    out
}

/// Vite's prepareOutDir (renderStart of every environment, the library's
/// and the server's included): under `build.copyPublicDir` the public
/// directory is copied into the output directory before the bundle is
/// written, with a warning when the two are not separate folders.
pub(crate) fn copy_public_into(
    root: &Path,
    config: &oj_config::OjConfig,
    out_dir: &Path,
) -> anyhow::Result<()> {
    if config
        .build
        .as_ref()
        .and_then(|b| b.copy_public_dir)
        .is_some_and(|copy| !copy)
    {
        return Ok(());
    }
    let Some(public_dir) = oj_config::public_dir(config, root).filter(|p| p.is_dir()) else {
        return Ok(());
    };
    let (out, public) = (canonical_or_self(out_dir), canonical_or_self(&public_dir));
    if out == public || out.starts_with(&public) || public.starts_with(&out) {
        build_warning(format!(
            "\n(!) The public directory feature may not work correctly. outDir {} and publicDir {} are not separate folders.\n",
            out_dir.display(),
            public_dir.display()
        ));
    }
    copy_public_dir(&public_dir, out_dir)
}

pub(crate) fn copy_public_dir(src: &Path, dest: &Path) -> anyhow::Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if from.is_dir() {
            fs::create_dir_all(&to)?;
            copy_public_dir(&from, &to)?;
        } else {
            // Vite's copyDir (`fs.copyFileSync`): a file already there (one a
            // build kept under `emptyOutDir: false`) is overwritten; the copy
            // runs at renderStart, so the bundle written after it wins over
            // a public file of the same name.
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

// Shared state for chunks/pages a plugin emits during the build. Held by both
// OjUserPlugin (which fills it inside hooks) and build() (which reads the
// collected HTML pages afterward to render them).
#[derive(Debug)]
pub(crate) struct EmitState {
    root: PathBuf,
    // oj chunk ref id -> rolldown ref id, resolved to the hashed name later.
    pub(crate) chunk_refs: std::sync::Mutex<std::collections::HashMap<String, String>>,
    // oj ref id -> an already-resolved output name (emitted `.html` pages, whose
    // output path is known at emit time rather than via rolldown).
    direct_names: std::sync::Mutex<std::collections::HashMap<String, String>>,
    // `.html` pages a plugin emitted as chunks, to render after the build.
    html_docs: std::sync::Mutex<Vec<HtmlDoc>>,
}

impl EmitState {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            chunk_refs: std::sync::Mutex::new(std::collections::HashMap::new()),
            direct_names: std::sync::Mutex::new(std::collections::HashMap::new()),
            html_docs: std::sync::Mutex::new(Vec::new()),
        }
    }
}

/// A chunk's stylesheet as the plain build's css plugin wrote it in
/// renderChunk (Vite's css-post emits a chunk's sheet there), for the bundle
/// the hooks see: the modules whose CSS it holds, its file under the output
/// directory and its text.
#[derive(Debug, Clone)]
pub(crate) struct PlainChunkSheet {
    modules: Vec<PathBuf>,
    file: String,
    css: Arc<str>,
}

type SheetRecord = Arc<Mutex<Vec<PlainChunkSheet>>>;

/// The marker Vite's finalizeCss appends to a sheet before emitting it
/// (vitejs/vite#18038) and css-post's generateBundle strips off every `.css`
/// asset: a sheet's name hashes the marker the file no longer has.
const VITE_CSS_HASH_MARKER: &str = "/*$vite$:1*/";

/// The sheets a build has named so far, by content. Vite emits every sheet
/// through rolldown's `emitFile`, which dedups assets by source hash: the
/// first name stands for every later sheet of the same bytes (css-codesplit:
/// `style.css` and `style2.css` of one content are one file). The chunks'
/// sheets register here in renderChunk order, so a chunk's hash
/// (augmentChunkHash) and the written file agree on the name.
#[derive(Debug, Default)]
struct SheetRegistry {
    /// `css_asset_hash` of a sheet -> its output file.
    by_hash: std::collections::HashMap<String, String>,
    /// `?url` sheets emitted through rolldown, `(hash, reference id)`: named
    /// once the build phase ends (while it lasts, a later emit of the same
    /// bytes under a shorter name renames the asset).
    url_refs: Vec<(String, String)>,
}

type SharedSheetRegistry = Arc<Mutex<SheetRegistry>>;

type UrlPostfixes = Arc<Mutex<std::collections::HashMap<String, FileUrlMetadata>>>;

type FileUrlAssets = Arc<Mutex<Vec<(String, String)>>>;

impl SheetRegistry {
    /// The name every sheet hashing to `hash` goes by: `name` for the first
    /// one registered.
    fn name_for(&mut self, hash: &str, name: String) -> String {
        self.by_hash.entry(hash.to_string()).or_insert(name).clone()
    }

    /// Register the `?url` sheets rolldown has named by now.
    fn resolve_url_refs(&mut self, ctx: &PluginContext) {
        let refs = std::mem::take(&mut self.url_refs);
        for (hash, reference) in refs {
            if let Ok(file) = ctx.get_file_name(&reference) {
                self.by_hash.entry(hash).or_insert_with(|| file.to_string());
            }
        }
    }
}

/// A finished sheet as Vite emits it: the hash marker appended, unless the
/// sheet is empty (finalizeCss returns `''` then, marker and all).
fn vite_marked_css(css: String) -> String {
    if css.is_empty() {
        css
    } else {
        css + VITE_CSS_HASH_MARKER
    }
}

/// css-post's generateBundle strips the hash marker off every `.css` asset:
/// the `?url` sheets rolldown wrote carry it until here.
fn strip_css_hash_markers(
    output: &mut rolldown::BundleOutput,
    out_dir: &Path,
) -> anyhow::Result<()> {
    for out in output.assets.iter_mut() {
        let rolldown_common::Output::Asset(asset) = out else {
            continue;
        };
        if !asset.filename.ends_with(".css") {
            continue;
        }
        let rolldown_common::StrOrBytes::Str(source) = &asset.source else {
            continue;
        };
        if !source.contains(VITE_CSS_HASH_MARKER) {
            continue;
        }
        let stripped = source.replace(VITE_CSS_HASH_MARKER, "");
        fs::write(out_dir.join(asset.filename.as_str()), &stripped)?;
        Arc::make_mut(asset).source = rolldown_common::StrOrBytes::Str(stripped);
    }
    Ok(())
}

#[derive(Debug)]
struct OjUserPlugin {
    host: Arc<PluginHost>,
    /// The chunks' stylesheets the css plugin wrote (see [`PlainChunkSheet`]),
    /// for the bundle a generateBundle or writeBundle hook sees; None for a
    /// bundle whose CSS is not split.
    sheets_record: Option<SheetRecord>,
    /// Whether `build.manifest` is on: the bundle the hooks see then carries
    /// the manifest as an asset, as Vite's does.
    manifest: bool,
    render_chunk_enabled: Arc<tokio::sync::OnceCell<bool>>,
    emit: Arc<EmitState>,
    map_warnings: Arc<MapWarnings>,
    // Vite/rolldown push hook filters into the bundler so a filtered hook never
    // runs for a module it does not claim; the host's live plan gates the
    // isolate RPCs the same way. It only over-approximates (the host
    // re-filters per plugin), so a gated-out call is one no plugin would have
    // acted on. This construction-time snapshot only decides HookUsage bits;
    // per-call gates read the live plan, which a respawned host resets.
    gate: oj_server::plugins::BuildHookPlan,
    // `--debug hook-gate`: count gated-out RPCs and report at closeBundle,
    // so a test can assert the gate actually skipped something. Unit tests
    // always count, and read the totals back by app root (`gate_skips`).
    gate_debug: bool,
    gate_count: bool,
    skipped_resolve: std::sync::atomic::AtomicU64,
    skipped_load: std::sync::atomic::AtomicU64,
    skipped_transform: std::sync::atomic::AtomicU64,
    /// Lowers the code `this.getModuleInfo` reads.
    jsx: oj_compiler::JsxConfig,
    /// Whether rolldown's buildEnd calls the plugins' (a bundle whose caller
    /// does not run it itself).
    build_end: bool,
    /// The bundle's graph as the host reads it, from buildStart: the outputs'
    /// text goes on it while a hook that sees the whole bundle runs.
    graph: std::sync::Mutex<Option<Arc<bundle_graph::RolldownGraph>>>,
}

impl OjUserPlugin {
    fn with_build_end(mut self) -> Self {
        self.build_end = true;
        self
    }

    fn new(
        host: Arc<PluginHost>,
        emit: Arc<EmitState>,
        gate: oj_server::plugins::BuildHookPlan,
        jsx: oj_compiler::JsxConfig,
    ) -> Self {
        Self {
            host,
            jsx,
            render_chunk_enabled: Arc::new(tokio::sync::OnceCell::new()),
            emit,
            map_warnings: Arc::default(),
            gate,
            gate_debug: oj_server::plugins::hook_gate_debug(),
            gate_count: oj_server::plugins::hook_gate_debug() || cfg!(test),
            skipped_resolve: Default::default(),
            skipped_load: Default::default(),
            skipped_transform: Default::default(),
            build_end: false,
            graph: std::sync::Mutex::new(None),
            sheets_record: None,
            manifest: true,
        }
    }

    /// The bundle the hooks see: the css plugin's sheets (`record`) and the
    /// manifest when `build.manifest` is on.
    fn with_bundle_view(mut self, record: SheetRecord, manifest: bool) -> Self {
        self.sheets_record = Some(record);
        self.manifest = manifest;
        self
    }

    /// The sheets the css plugin wrote, as the bundle hooks see them: the
    /// chunks' `viteMetadata.importedCss`, and an asset per sheet named
    /// after it, with the original file name Vite's css-post gives a chunk's
    /// sheet (getChunkOriginalFileName: the chunk's facade module, relative
    /// to the root; an HTML page's is the page).
    fn hook_sheets(&self, bundle: &[rolldown_common::Output]) -> Option<ChunkSheets> {
        let record = self.sheets_record.as_ref()?.lock().unwrap();
        if record.is_empty() {
            return None;
        }
        let root = &self.emit.root;
        let mut by_module: Vec<(PathBuf, String)> = Vec::new();
        let mut assets: Vec<(String, String)> = Vec::new();
        let mut origins: std::collections::HashMap<String, Vec<String>> = Default::default();
        for sheet in record.iter() {
            for module in &sheet.modules {
                by_module.push((module.clone(), sheet.file.clone()));
            }
            assets.push((sheet.file.clone(), sheet.css.to_string()));
            let owner = bundle.iter().find_map(|out| match out {
                rolldown_common::Output::Chunk(c)
                    if c.module_ids.iter().any(|id| {
                        let id: &str = id.as_ref();
                        let path = Path::new(id.split(['?', '#']).next().unwrap_or(id));
                        sheet.modules.iter().any(|m| m == path)
                    }) =>
                {
                    c.facade_module_id.as_ref()
                }
                _ => None,
            });
            // Vite's getChunkOriginalFileName: the facade relative to the
            // root (a NUL stripped), the manifest's key for the chunk.
            if let Some(rel) =
                owner.and_then(|facade| chunk_source_key(Some(facade.as_ref()), root))
            {
                origins.insert(sheet.file.clone(), vec![rel]);
            }
        }
        Some(
            ChunkSheets::new(by_module)
                .with_sheet_assets(assets)
                .with_sheet_origins(origins),
        )
    }
}

// The rolldown module type a plugin-loaded id should parse as, from its
// extension (query stripped). Defaults to Js, matching Rollup/Vite treating an
// extensionless virtual id as JavaScript.
pub(crate) fn module_type_for_id(id: &str) -> rolldown_common::ModuleType {
    use rolldown_common::ModuleType;
    let path = id.split(['?', '#']).next().unwrap_or(id);
    match Path::new(path).extension().and_then(|e| e.to_str()) {
        Some("jsx") => ModuleType::Jsx,
        Some("tsx") => ModuleType::Tsx,
        Some("ts" | "mts" | "cts") => ModuleType::Ts,
        Some("json") => ModuleType::Json,
        _ => ModuleType::Js,
    }
}

/// The source-map warnings of one build, each printed once.
#[derive(Debug, Default)]
pub(crate) struct MapWarnings(Mutex<std::collections::HashSet<String>>);

impl MapWarnings {
    fn warn(&self, text: String) {
        if self.0.lock().unwrap().insert(text.clone()) {
            eprintln!("oj build warning: {text}");
        }
    }

    #[cfg(test)]
    pub(crate) fn printed(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().cloned().collect()
    }
}

/// Which hook's chain `host_chain_map` collapses: rolldown breaks a module's
/// transform chain at a missing map, but only skips that step's map in a
/// chunk's renderChunk chain.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChainHook {
    Transform,
    RenderChunk,
}

/// The module type a plugin's transform left the code as, for rolldown:
/// vite:oxc's strip returns its lowered code as `"js"`, so rolldown's own
/// TypeScript transform does not run over it again (on a `.tsx` id it would
/// drop an import the lowered JSX no longer refers to, `React`'s, which
/// `vite build` keeps for its side effects).
pub(crate) fn host_module_type(name: Option<&str>) -> Option<rolldown_common::ModuleType> {
    match name? {
        "js" => Some(rolldown_common::ModuleType::Js),
        "jsx" => Some(rolldown_common::ModuleType::Jsx),
        "ts" => Some(rolldown_common::ModuleType::Ts),
        "tsx" => Some(rolldown_common::ModuleType::Tsx),
        "json" => Some(rolldown_common::ModuleType::Json),
        "css" => Some(rolldown_common::ModuleType::Css),
        _ => None,
    }
}

/// The one map rolldown takes for the host's plugin chain: the plugins' maps
/// collapsed in order. A plugin that changed the code without a map breaks
/// the chain as rolldown does for `hook`, and so does a map that cannot be
/// read; `warnings` names the plugin, since rolldown's own warning would name
/// oj's wrapper.
pub(crate) fn host_chain_map(
    sourcemap: bool,
    t: &oj_server::plugins::HostTransform,
    hook: ChainHook,
    warnings: Option<&MapWarnings>,
) -> HookTransformOutputMap {
    if !sourcemap {
        return HookTransformOutputMap::Omitted;
    }
    let warn = |text: String| {
        if let Some(w) = warnings {
            w.warn(text);
        }
    };
    if let Some(name) = &t.map_broken {
        warn(format!(
            "Sourcemap is likely to be incorrect: a plugin ({name}) was used to transform files, but didn't generate a sourcemap for the transformation."
        ));
        if hook == ChainHook::Transform {
            return HookTransformOutputMap::Omitted;
        }
    }
    let mut maps = Vec::with_capacity(t.maps.len());
    for (i, json) in t.maps.iter().enumerate() {
        let Some(map) = parse_plugin_map(json) else {
            let name = t.map_plugins.get(i).map_or("?", String::as_str);
            warn(format!(
                "Sourcemap is likely to be incorrect: a plugin ({name}) returned a sourcemap oj cannot read."
            ));
            if hook == ChainHook::Transform {
                return HookTransformOutputMap::Omitted;
            }
            continue;
        };
        maps.push(map);
    }
    match maps.as_slice() {
        [] if t.map_broken.is_some() => HookTransformOutputMap::Omitted,
        [] => HookTransformOutputMap::Null,
        [one] => one.clone().into(),
        all => rolldown_sourcemap::collapse_sourcemaps(&all.iter().collect::<Vec<_>>()).into(),
    }
}

/// A plugin's map as rolldown's JS side takes it: an object that leaves out
/// `version`, `sources` or `names` still reads (rolldown fills `sources` with
/// the module id afterwards).
fn parse_plugin_map(json: &str) -> Option<rolldown_sourcemap::SourceMap> {
    if let Ok(map) = oxc_sourcemap::SourceMap::from_json_string(json) {
        return Some(map.into_owned());
    }
    let mut v: serde_json::Value = serde_json::from_str(json).ok()?;
    let o = v.as_object_mut()?;
    o.entry("version").or_insert(3.into());
    o.entry("sources").or_insert(serde_json::json!([""]));
    o.entry("names").or_insert(serde_json::json!([]));
    let json = v.to_string();
    oxc_sourcemap::SourceMap::from_json_string(&json)
        .ok()
        .map(|m| m.into_owned())
}

// Forward chunks a plugin emitted (in buildStart or transform) to rolldown as
// build roots. A `.html` id is not a JS module: its `<script type=module>` are
// emitted as JS entries instead and the page is queued for rendering, with the
// ref id resolving to the page's output path.
pub(crate) fn forward_emitted_chunks(
    ctx: &PluginContext,
    chunks: &[oj_server::plugins::ChunkEmit],
    emit: &EmitState,
) {
    if chunks.is_empty() {
        return;
    }
    for c in chunks {
        if c.id.ends_with(".html") {
            forward_emitted_html(ctx, c, emit);
            continue;
        }
        let emitted = rolldown_common::EmittedChunk {
            id: c.id.clone(),
            name: c.name.clone().map(Into::into),
            file_name: c.file_name.clone().map(Into::into),
            preserve_entry_signatures: c
                .preserve_signature
                .as_ref()
                .and_then(preserve_entry_signatures_of),
            ..Default::default()
        };
        if let Ok(rd_ref) = ctx.emit_chunk(emitted) {
            emit.chunk_refs
                .lock()
                .unwrap()
                .insert(c.ref_id.clone(), rd_ref.to_string());
        }
    }
}

fn forward_emitted_html(ctx: &PluginContext, c: &oj_server::plugins::ChunkEmit, emit: &EmitState) {
    let abs = if Path::new(&c.id).is_absolute() {
        PathBuf::from(&c.id)
    } else {
        emit.root.join(&c.id)
    };
    let Ok(content) = fs::read_to_string(&abs) else {
        return;
    };
    let html_dir = abs.parent().unwrap_or(&emit.root).to_path_buf();
    let out_rel = abs
        .strip_prefix(&emit.root)
        .map(|p| p.display().to_string().replace('\\', "/"))
        .unwrap_or_else(|_| {
            abs.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| c.id.clone())
        });
    let scripts: Vec<HtmlScript> = module_script_srcs(&content)
        .into_iter()
        .map(|src| {
            let sabs = resolve_html_ref(&src, &html_dir, &emit.root);
            let emitted = rolldown_common::EmittedChunk {
                id: sabs.display().to_string(),
                name: sabs.file_stem().and_then(|s| s.to_str()).map(Into::into),
                ..Default::default()
            };
            let _ = ctx.emit_chunk(emitted);
            HtmlScript { src, abs: sabs }
        })
        .collect();
    emit.direct_names
        .lock()
        .unwrap()
        .insert(c.ref_id.clone(), out_rel.clone());
    let module_scripts_async = html_tags::module_script_async_flags(&content);
    emit.html_docs.lock().unwrap().push(HtmlDoc {
        out_rel,
        src_html: content,
        scripts,
        refs: Vec::new(),
        module_scripts_async,
        dir: emit.root.clone(),
        entry: None,
    });
}

impl Plugin for OjUserPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:user-plugins")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        let mut usage = rolldown_plugin::HookUsage::BuildStart
            | rolldown_plugin::HookUsage::GenerateBundle
            | rolldown_plugin::HookUsage::RenderChunk
            | rolldown_plugin::HookUsage::WriteBundle
            | rolldown_plugin::HookUsage::RenderStart
            | rolldown_plugin::HookUsage::CloseBundle;
        if self.build_end {
            usage |= rolldown_plugin::HookUsage::BuildEnd;
        }
        // When no user plugin has the hook at all, rolldown never needs to call
        // the Rust hook either.
        if self.gate.resolve_id.present {
            usage |= rolldown_plugin::HookUsage::ResolveId;
        }
        if self.gate.load.present {
            usage |= rolldown_plugin::HookUsage::Load;
        }
        if self.gate.transform.present {
            usage |= rolldown_plugin::HookUsage::Transform;
        }
        usage
    }

    async fn build_end(
        &self,
        _ctx: &PluginContext,
        args: Option<&rolldown_plugin::HookBuildEndArgs<'_>>,
    ) -> rolldown_plugin::HookNoopReturn {
        if !self.build_end {
            return Ok(());
        }
        let error = args.map(|a| {
            a.errors
                .iter()
                .map(|e| e.to_diagnostic().to_string())
                .collect::<Vec<_>>()
                .join("\n")
        });
        self.host
            .build_end(error.as_deref())
            .await
            .map_err(|e| anyhow::anyhow!("plugin buildEnd failed:\n{e}"))
    }

    async fn build_start(
        &self,
        ctx: &PluginContext,
        _args: &rolldown_plugin::HookBuildStartArgs<'_>,
    ) -> rolldown_plugin::HookNoopReturn {
        let graph = bundle_graph::RolldownGraph::new(ctx, self.jsx.clone());
        *self.graph.lock().unwrap() = Some(Arc::clone(&graph));
        self.host.set_bundle_graph(graph);
        // Vite/rolldown: a rejecting buildStart fails the build.
        match self.host.build_start().await {
            Ok(chunks) => forward_emitted_chunks(ctx, &chunks, &self.emit),
            Err(e) => return Err(anyhow::anyhow!("plugin buildStart failed:\n{e}")),
        }
        Ok(())
    }

    fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> impl std::future::Future<Output = HookResolveIdReturn> + Send {
        let pass = self.host.hook_wants_resolve_id(args.specifier);
        if !pass && self.gate_count {
            self.skipped_resolve
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // The future may borrow `args` (see `OjCssPlugin::load`): nothing is
        // copied for the modules the plugins do not resolve.
        let host = &self.host;
        let spec: &str = args.specifier;
        let importer = args.importer.unwrap_or("");
        async move {
            if !pass {
                return Ok(None);
            }
            host.resolve_id(spec, importer)
                .await
                .map(|r| r.map(HookResolveIdOutput::from_id))
                .map_err(|e| anyhow::anyhow!("plugin resolveId failed for {spec}:\n{e}"))
        }
    }

    fn load(
        &self,
        _ctx: SharedLoadPluginContext,
        args: &HookLoadArgs<'_>,
    ) -> impl std::future::Future<Output = HookLoadReturn> + Send {
        // A stylesheet oj compiles asks the plugins' load hooks itself
        // (compile_stylesheet), then runs every transform slot on what they
        // return, as Vite runs vite:css on a plugin-served sheet.
        let pass = self.host.hook_wants_load(args.id) && !is_compiled_stylesheet(args.id);
        if !pass && self.gate_count {
            self.skipped_load
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let host = &self.host;
        let id: &str = args.id;
        let plugin = self.name();
        async move {
            if !pass {
                return Ok(None);
            }
            // A throwing plugin `load`/`transform` fails the build, as in Vite;
            // bundling the raw source instead would ship wrong output silently.
            host.load(id)
                .await
                .map_err(|e| oj_server::load_error::load_failed(plugin, id, anyhow::anyhow!(e)))
                .map(|loaded| {
                    loaded.map(|code| {
                        let path = id.split(['?', '#']).next().unwrap_or(id);
                        if path.ends_with(".css") {
                            // A plugin-served virtual CSS module (e.g. UnoCSS's layer
                            // placeholder): its real CSS is routed through the
                            // `vite:css-post` shim, so keep an empty side-effect stub
                            // in the graph (so the plugin's build hook still sees the
                            // module) rather than parsing CSS as JS.
                            return HookLoadOutput {
                                code: arcstr::ArcStr::from("export {};\n"),
                                module_type: Some(rolldown_common::ModuleType::Js),
                                side_effects: Some(
                                    rolldown_common::side_effects::HookSideEffects::NoTreeshake,
                                ),
                                ..Default::default()
                            };
                        }
                        HookLoadOutput {
                            code: arcstr::ArcStr::from(code),
                            // Infer the type from the id so a plugin-served virtual
                            // module keeps its JSX/TS semantics (e.g. unplugin-icons'
                            // `~icons/*.jsx`); a hardcoded Js made oxc parse the JSX
                            // as plain JS and fail.
                            module_type: Some(module_type_for_id(id)),
                            ..Default::default()
                        }
                    })
                })
        }
    }

    fn transform(
        &self,
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        let pass = self.host.hook_wants_transform(args.id, args.code.as_str());
        if !pass && self.gate_count {
            self.skipped_transform
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let host = Arc::clone(&self.host);
        let emit = Arc::clone(&self.emit);
        let code: &str = args.code;
        let id: &str = args.id;
        let sourcemap = ctx.inner.options().is_sourcemap_enabled();
        let map_warnings = Arc::clone(&self.map_warnings);
        async move {
            if !pass {
                return Ok(None);
            }
            // A `.svg` is componentized (or left as an asset) in the load hook, where
            // the plugin transform chain already ran on the raw markup. Re-running it
            // here would feed svgr its own component output (or an `export default`
            // asset stub) and corrupt it, so skip svg ids.
            if id.split('?').next().unwrap_or(id).ends_with(".svg") {
                return Ok(None);
            }
            let transformed = if is_compiled_stylesheet(id) {
                host.transform_phase(code, id, "post").await
            } else {
                host.transform(code, id, "{}").await
            };
            match transformed {
                Ok(t) => {
                    forward_emitted_chunks(&ctx.inner, &t.chunks, &emit);
                    if t.code != code {
                        let map = host_chain_map(
                            sourcemap,
                            &t,
                            ChainHook::Transform,
                            Some(&map_warnings),
                        );
                        Ok(Some(HookTransformOutput {
                            code: Some(t.code),
                            map,
                            module_type: host_module_type(t.module_type.as_deref()),
                            ..Default::default()
                        }))
                    } else {
                        Ok(None)
                    }
                }
                Err(e) => Err(anyhow::anyhow!("plugin transform failed for {id}:\n{e}")),
            }
        }
    }

    async fn generate_bundle(
        &self,
        ctx: &PluginContext,
        args: &mut rolldown_plugin::HookGenerateBundleArgs<'_>,
    ) -> rolldown_plugin::HookNoopReturn {
        // Resolve the final hashed name of every chunk the plugin emitted and
        // seed them into the sidecar so `this.getFileName(refId)` (read here in
        // generateBundle) returns the real output filename.
        let refs: Vec<(String, String)> = self
            .emit
            .chunk_refs
            .lock()
            .unwrap()
            .iter()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect();
        let direct: Vec<(String, String)> = self
            .emit
            .direct_names
            .lock()
            .unwrap()
            .iter()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect();
        if !refs.is_empty() || !direct.is_empty() {
            let mut map = serde_json::Map::new();
            for (oj_ref, rd_ref) in refs {
                if let Ok(name) = ctx.get_file_name(&rd_ref) {
                    map.insert(oj_ref, serde_json::Value::String(name.to_string()));
                }
            }
            // Emitted `.html` pages resolve directly to their output path.
            for (oj_ref, name) in direct {
                map.insert(oj_ref, serde_json::Value::String(name));
            }
            if !map.is_empty() {
                let _ = self
                    .host
                    .seed_chunk_names(&serde_json::Value::Object(map).to_string())
                    .await;
            }
        }
        if !self.host.has_generate_bundle().await {
            return Ok(());
        }
        let graph = self.graph.lock().unwrap().clone();
        let sheets = self.hook_sheets(args.bundle);
        let manifest_root = self.manifest.then_some(self.emit.root.as_path());
        let mutated = match &graph {
            // The hooks read a text through the bundle's graph when they ask
            // for one; the call carries the bundle's metadata.
            Some(graph) => {
                let (bundle_json, texts) =
                    serialize_bundle_for_hooks(args.bundle, manifest_root, sheets.as_ref());
                let _texts = graph.with_output_texts(texts);
                self.host.generate_bundle(&bundle_json, args.is_write).await
            }
            None if self.manifest => {
                let bundle_json = serialize_bundle_with_vite_manifest(
                    args.bundle,
                    &self.emit.root,
                    sheets.as_ref(),
                );
                self.host.generate_bundle(&bundle_json, args.is_write).await
            }
            None => {
                let bundle_json = BundleJson {
                    bundle: args.bundle,
                    sheets: sheets.as_ref(),
                    manifest: None,
                    texts: true,
                }
                .to_string();
                self.host.generate_bundle(&bundle_json, args.is_write).await
            }
        }
        .map_err(|e| anyhow::anyhow!("plugin generateBundle failed:\n{e}"))?;
        if let Some(mutated) = mutated {
            // The sheets oj wrote ride along in the hooks' bundle (see
            // `hook_sheets`): one a hook assigned is not rolldown's to write
            // under its old name. oj's plain build writes its sheets from
            // the modules' CSS after the bundle, so the edit is not applied.
            let sheet_files: std::collections::HashSet<String> = sheets
                .as_ref()
                .map(|s| s.sheet_asset_files().map(str::to_string).collect())
                .unwrap_or_default();
            let changed = apply_bundle_mutations_except(args.bundle, &mutated, |file| {
                sheet_files.contains(file)
            });
            if let Some(changed) = changed {
                for file in &sheet_files {
                    let what = match changed.get(file) {
                        None => Some("removed"),
                        Some(e)
                            if e.get("fileName")
                                .and_then(|f| f.as_str())
                                .is_some_and(|f| f != file) =>
                        {
                            Some("renamed")
                        }
                        Some(e) if e.get("source").is_some() => Some("changed"),
                        Some(_) => None,
                    };
                    if let Some(what) = what {
                        eprintln!(
                            "oj build: (!) a generateBundle hook {what} the stylesheet {file}; a plain build writes its stylesheets after the hooks, so the change is not applied"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn render_chunk(
        &self,
        _ctx: &PluginContext,
        args: &HookRenderChunkArgs<'_>,
    ) -> impl std::future::Future<Output = HookRenderChunkReturn> + Send {
        let host = Arc::clone(&self.host);
        let enabled = Arc::clone(&self.render_chunk_enabled);
        let code = Arc::clone(&args.code);
        let sourcemap = args.options.is_sourcemap_enabled();
        let map_warnings = Arc::clone(&self.map_warnings);
        // Once the first call learned no plugin has renderChunk, later chunks
        // skip the JSON serialization too, not just the RPC.
        let chunk_json = if enabled.get() == Some(&false) {
            String::new()
        } else {
            serialize_rendered_chunk(&args.chunk)
        };
        let format = match args.options.format {
            rolldown_common::OutputFormat::Esm => "es",
            rolldown_common::OutputFormat::Cjs => "cjs",
            rolldown_common::OutputFormat::Iife => "iife",
            rolldown_common::OutputFormat::Umd => "umd",
        };
        async move {
            let on = *enabled
                .get_or_init(|| async { host.has_render_chunk().await })
                .await;
            if !on {
                return Ok(None);
            }
            match host.render_chunk(&code, &chunk_json, format).await {
                Ok(t) if t.code != *code => {
                    let map =
                        host_chain_map(sourcemap, &t, ChainHook::RenderChunk, Some(&map_warnings));
                    Ok(Some(HookRenderChunkOutput { code: t.code, map }))
                }
                _ => Ok(None),
            }
        }
    }

    async fn write_bundle(
        &self,
        _ctx: &PluginContext,
        args: &mut rolldown_plugin::HookWriteBundleArgs<'_>,
    ) -> rolldown_plugin::HookNoopReturn {
        if !self.host.has_write_bundle().await {
            return Ok(());
        }
        let graph = self.graph.lock().unwrap().clone();
        let sheets = self.hook_sheets(args.bundle);
        match &graph {
            Some(graph) => {
                let (bundle_json, texts) =
                    serialize_bundle_for_hooks(args.bundle, None, sheets.as_ref());
                let _texts = graph.with_output_texts(texts);
                self.host.write_bundle(&bundle_json, true).await
            }
            None => {
                let bundle_json = BundleJson {
                    bundle: args.bundle,
                    sheets: sheets.as_ref(),
                    manifest: None,
                    texts: true,
                }
                .to_string();
                self.host.write_bundle(&bundle_json, true).await
            }
        }
        .map_err(|e| anyhow::anyhow!("plugin writeBundle failed:\n{e}"))
    }

    async fn render_start(
        &self,
        _ctx: &PluginContext,
        _args: &rolldown_plugin::HookRenderStartArgs<'_>,
    ) -> rolldown_plugin::HookNoopReturn {
        self.host
            .render_start()
            .await
            .map_err(|e| anyhow::anyhow!("plugin renderStart failed:\n{e}"))
    }

    async fn close_bundle(
        &self,
        _ctx: &PluginContext,
        _args: Option<&rolldown_plugin::HookCloseBundleArgs<'_>>,
    ) -> rolldown_plugin::HookNoopReturn {
        if self.gate_debug {
            use std::sync::atomic::Ordering::Relaxed;
            eprintln!(
                "oj: hook gate skipped resolveId={} load={} transform={}",
                self.skipped_resolve.load(Relaxed),
                self.skipped_load.load(Relaxed),
                self.skipped_transform.load(Relaxed),
            );
        }
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::Relaxed;
            GATE_SKIPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((
                    self.emit.root.clone(),
                    [
                        self.skipped_resolve.load(Relaxed),
                        self.skipped_load.load(Relaxed),
                        self.skipped_transform.load(Relaxed),
                    ],
                ));
        }
        self.host
            .close_bundle()
            .await
            .map_err(|e| anyhow::anyhow!("plugin closeBundle failed:\n{e}"))
    }
}

/// Rollup's `chunk.modules`, `{ [id]: RenderedModule }`: plugins like @crxjs
/// walk its keys (module ids) and read renderedExports; dependency reports
/// read renderedLength to tell kept modules from tree-shaken ones.
fn rendered_modules(modules: &rolldown_common::Modules) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (id, rm) in modules.keys.iter().zip(modules.values.iter()) {
        map.insert(
            id.as_str().to_string(),
            serde_json::json!({
                "renderedExports": rm
                    .rendered_exports
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>(),
                "renderedLength": rm.code().map_or(0, |c| c.encode_utf16().count()),
            }),
        );
    }
    serde_json::Value::Object(map)
}

pub(crate) fn serialize_rendered_chunk(chunk: &rolldown_common::RollupRenderedChunk) -> String {
    // `chunk.modules` (keyed by module id) is read by renderChunk hooks such as
    // UnoCSS's `unocss:global:build:generate` to find their virtual layer module.
    let modules = rendered_modules(&chunk.modules);
    serde_json::json!({
        "type": "chunk",
        "fileName": chunk.filename.to_string(),
        "name": chunk.name.to_string(),
        "isEntry": chunk.is_entry,
        "isDynamicEntry": chunk.is_dynamic_entry,
        "facadeModuleId": chunk.facade_module_id.as_ref().map(|f| f.as_str().to_string()),
        "moduleIds": chunk.module_ids.iter().map(|m| m.as_str().to_string()).collect::<Vec<_>>(),
        "modules": modules,
        "imports": chunk.imports.iter().map(|i| i.to_string()).collect::<Vec<_>>(),
        "dynamicImports": chunk.dynamic_imports.iter().map(|i| i.to_string()).collect::<Vec<_>>(),
        "exports": chunk.exports.iter().map(|e| e.to_string()).collect::<Vec<_>>(),
    })
    .to_string()
}

pub(crate) fn serialize_bundle(bundle: &[rolldown_common::Output]) -> String {
    BundleJson {
        bundle,
        sheets: None,
        manifest: None,
        texts: true,
    }
    .to_string()
}

/// [`serialize_bundle`] for a bundle whose stylesheets were emitted outside
/// it: every chunk carries Vite's `viteMetadata`, `importedCss` the sheets
/// of the modules it holds.
pub(crate) fn serialize_bundle_with_sheets(
    bundle: &[rolldown_common::Output],
    sheets: &ChunkSheets,
) -> String {
    BundleJson {
        bundle,
        sheets: Some(sheets),
        manifest: None,
        texts: true,
    }
    .to_string()
}

/// The bundle for a `generateBundle` (with `manifest_root`, which adds the
/// synthetic `.vite/manifest.json` asset) or `writeBundle` hook, without
/// its outputs' text: the JSON names every file and carries its metadata,
/// and the plugin host reads a chunk's code or an asset's source through
/// the returned lookup (`bundleOutputText`, set on the bundle's
/// [`bundle_graph::RolldownGraph`] for the hook's duration) when a hook
/// asks for one. The whole bundle's text is hundreds of MB on a large app,
/// copied several times on its way into the isolate, and a hook reads a
/// few files of it; the lookup copies one text per ask.
pub(crate) fn serialize_bundle_for_hooks(
    bundle: &[rolldown_common::Output],
    manifest_root: Option<&Path>,
    sheets: Option<&ChunkSheets>,
) -> (String, bundle_graph::OutputTexts) {
    use rolldown_common::{Output, StrOrBytes};
    use std::collections::HashMap;
    enum OutputText {
        Output(Output),
        Text(String),
    }
    let manifest = manifest_root.map(|root| manifest_json(bundle, root, sheets));
    let json = BundleJson {
        bundle,
        sheets,
        manifest: manifest.clone(),
        texts: false,
    }
    .to_string();
    // The same entries [`BundleJson`] wrote, by the same rules: a later
    // output under a name replaces the earlier, a sheet never replaces a
    // bundle file. An output is shared, not copied.
    let mut texts: HashMap<String, OutputText> = HashMap::with_capacity(bundle.len() + 1);
    for out in bundle {
        texts.insert(out.filename().to_string(), OutputText::Output(out.clone()));
    }
    if let Some(sheets) = sheets {
        for (file, source) in &sheets.sheet_assets {
            texts
                .entry(file.clone())
                .or_insert_with(|| OutputText::Text(sheet_text_for_hooks(source)));
        }
        for asset in &sheets.emitted_assets {
            texts
                .entry(asset.file.clone())
                .or_insert_with(|| OutputText::Text(asset_text_for_hooks(&asset.source)));
        }
    }
    if let Some(manifest) = manifest {
        texts.insert(
            ".vite/manifest.json".to_string(),
            OutputText::Text(manifest),
        );
    }
    let lookup: bundle_graph::OutputTexts = Arc::new(move |file: &str| match texts.get(file)? {
        OutputText::Output(Output::Chunk(c)) => Some(c.code.clone()),
        OutputText::Output(Output::Asset(a)) => match &a.source {
            StrOrBytes::Str(s) => Some(s.clone()),
            // A binary asset's bytes, base64 behind a marker the host turns
            // back into a Uint8Array (rolldown's `source` is never null).
            StrOrBytes::Bytes(bytes) => Some(format!("\0base64:{}", b64(bytes))),
        },
        OutputText::Text(text) => Some(text.clone()),
    });
    (json, lookup)
}

/// An emitted file's bytes as the hooks' text lookup hands them over: the
/// text itself, or base64 behind the marker the host turns back into a
/// Uint8Array (see [`serialize_bundle_for_hooks`]).
fn asset_text_for_hooks(source: &[u8]) -> String {
    match std::str::from_utf8(source) {
        Ok(text) => text.to_string(),
        Err(_) => format!("\0base64:{}", b64(source)),
    }
}

/// The bytes a hook handed back as an asset's `source`: the marker form of
/// [`asset_text_for_hooks`] decoded, any other text as it is.
fn asset_source_from_hooks(source: &str) -> rolldown_common::StrOrBytes {
    match source.strip_prefix("\0base64:") {
        Some(encoded) => match b64_decode(encoded) {
            Some(bytes) => rolldown_common::StrOrBytes::Bytes(bytes),
            None => rolldown_common::StrOrBytes::Str(source.to_string()),
        },
        None => rolldown_common::StrOrBytes::Str(source.to_string()),
    }
}

/// A sheet oj wrote as the hooks see it: with the hash marker, unless it is
/// blank (see [`BundleEntry::Sheet`]).
fn sheet_text_for_hooks(source: &str) -> String {
    if source.trim().is_empty() {
        source.to_string()
    } else {
        format!("{source}{VITE_HASH_UPDATE_MARKER}")
    }
}

/// Each chunk's `importedCss` and `importedAssets` as the generateBundle
/// hooks left them, by the chunk's file (see
/// [`ChunkSheets::with_chunk_metadata`]).
pub(crate) type ChunkMetadata = std::collections::HashMap<String, (Vec<String>, Vec<String>)>;

/// The stylesheets a build emitted outside its bundle, by source module:
/// what a chunk "imported" is the sheets of the modules it holds, which is
/// what Vite's css plugin records as a chunk's `viteMetadata.importedCss`.
pub(crate) struct ChunkSheets {
    by_module: std::collections::HashMap<PathBuf, String>,
    /// The sheets a chunk took over from the pure CSS chunks it imported, by
    /// the chunk's preliminary file name.
    inherited: std::collections::HashMap<String, Vec<String>>,
    /// The assets a chunk took over with those sheets (their `url()` files),
    /// by the chunk's preliminary file name (see `with_inherited_assets`).
    inherited_assets: std::collections::HashMap<String, Vec<String>>,
    /// The assets written for a module, by module id (see `with_assets`).
    assets_by_module: std::collections::HashMap<String, Vec<String>>,
    /// Every asset written, with its source file.
    asset_rows: Vec<(PathBuf, String)>,
    /// The stylesheets written, each with its text, for the bundle the
    /// generateBundle hooks see (see `with_sheet_assets`).
    sheet_assets: Vec<(String, String)>,
    /// The worker bundles' manifest rows (`_worker_<file>`), appended after
    /// the sorted rows as Vite's worker cache appends them, and the files
    /// those bundles emitted, which get no row of their own.
    worker_rows: Vec<(String, serde_json::Value)>,
    worker_assets: std::collections::HashSet<String>,
    /// The sheets of dropped pure CSS chunks with no facade module: rows
    /// keyed `_<file>` (css-post's asset carries no original file name).
    pure_sheets: Vec<String>,
    /// A sheet asset's `originalFileNames` (Vite's css-post emits a chunk's
    /// sheet under the chunk's original file name), by sheet file; a sheet
    /// listed here with none has an empty list, as a pure chunk's does.
    sheet_origins: std::collections::HashMap<String, Vec<String>>,
    /// The other files the build wrote outside its bundle (see
    /// `with_emitted_assets`).
    emitted_assets: Vec<EmittedAssetEntry>,
    /// The original file names hooks gave an emitted asset by emitting its
    /// bytes again (rolldown dedupes the two into one asset under every
    /// name), by file: the manifest keeps a row under each.
    asset_origins: std::collections::HashMap<String, Vec<String>>,
    /// A chunk's `importedCss` and `importedAssets` as the generateBundle
    /// hooks left them when Vite's manifest plugin reads them, by the
    /// chunk's file (see `with_chunk_metadata`): `of` and `assets_of` are
    /// these for such a chunk.
    chunk_metadata: ChunkMetadata,
}

/// A file a Start bundle wrote outside rolldown's bundle (a `?url` import's
/// file, a sheet's `url()` file, a `?worker` entry), as the bundle hooks
/// see it: Vite's asset plugin emits each through rolldown, so a hook finds
/// it in the bundle, named after its source and carrying its bytes, and may
/// delete it or emit it again under another name.
#[derive(Debug, Clone)]
pub(crate) struct EmittedAssetEntry {
    /// The file under the output directory.
    pub file: String,
    /// Rollup's `names`: the source file's base name; none for a file
    /// emitted under a file name alone (a worker entry, a hook's re-emit).
    pub names: Vec<String>,
    /// Rollup's `originalFileNames`: the source, root-relative.
    pub original_file_names: Vec<String>,
    pub source: Vec<u8>,
}

impl ChunkSheets {
    /// `sheets`: each source file and the file it was written as, relative
    /// to the output directory (`assets/app-<hash>.css`).
    pub fn new(sheets: Vec<(PathBuf, String)>) -> Self {
        Self {
            by_module: sheets.into_iter().collect(),
            inherited: Default::default(),
            inherited_assets: Default::default(),
            assets_by_module: Default::default(),
            asset_rows: Vec::new(),
            sheet_assets: Vec::new(),
            worker_rows: Vec::new(),
            worker_assets: Default::default(),
            pure_sheets: Vec::new(),
            sheet_origins: Default::default(),
            emitted_assets: Vec::new(),
            asset_origins: Default::default(),
            chunk_metadata: Default::default(),
        }
    }

    /// The chunks' metadata as the generateBundle hooks left it, by chunk
    /// file: Vite's manifest plugin rebuilds a chunk's row's `css` and
    /// `assets` from the chunk's `importedCss` and `importedAssets` Sets as
    /// its generateBundle finds them, so a hook's `delete(old); add(new)`
    /// of a sheet it re-emitted lists the sheet last. The manifest written
    /// after the hooks lists what they left; a Set a hook emptied leaves the
    /// row as the native plugin wrote it (`if (importedAssets?.size)`),
    /// here the records' own. The sheets a chunk takes over from the pure
    /// CSS chunks it imports follow its own (`of`): css-post's generateBundle
    /// adds them to the importer's Set before the manifest plugin reads it,
    /// and oj drops the pure chunks after the hooks.
    pub fn with_chunk_metadata(mut self, metadata: ChunkMetadata) -> Self {
        self.chunk_metadata = metadata;
        self
    }

    /// The files the build wrote outside its bundle, for the bundle the
    /// generateBundle hooks see (see [`EmittedAssetEntry`]); the sheets go
    /// through `with_sheet_assets`.
    pub fn with_emitted_assets(mut self, assets: Vec<EmittedAssetEntry>) -> Self {
        self.emitted_assets = assets;
        self
    }

    /// [`ChunkSheets::with_emitted_assets`]'s files.
    pub fn emitted_asset_files(&self) -> impl Iterator<Item = &str> {
        self.emitted_assets.iter().map(|a| a.file.as_str())
    }

    /// The original file names hooks added to emitted assets (see the field).
    pub fn with_asset_origins(
        mut self,
        origins: std::collections::HashMap<String, Vec<String>>,
    ) -> Self {
        self.asset_origins = origins;
        self
    }

    /// The sheets' original file names (see the field).
    pub fn with_sheet_origins(
        mut self,
        origins: std::collections::HashMap<String, Vec<String>>,
    ) -> Self {
        self.sheet_origins = origins;
        self
    }

    /// The stylesheets written (file under the output directory, text):
    /// the bundle a generateBundle hook sees holds them as Vite's does its
    /// css-post's assets, so a plugin appending to one (StyleX re-emits the
    /// sheet under a new hash) finds it there. rolldown's bundle never holds
    /// them, as oj writes the files itself.
    pub fn with_sheet_assets(mut self, sheets: Vec<(String, String)>) -> Self {
        self.sheet_assets = sheets;
        self
    }

    /// The files of [`ChunkSheets::with_sheet_assets`].
    pub fn sheet_asset_files(&self) -> impl Iterator<Item = &str> {
        self.sheet_assets.iter().map(|(file, _)| file.as_str())
    }

    /// [`ChunkSheets::with_sheet_assets`]'s sheets, file and text.
    pub fn sheet_assets(&self) -> &[(String, String)] {
        &self.sheet_assets
    }

    pub fn with_inherited(
        mut self,
        inherited: std::collections::HashMap<String, Vec<String>>,
    ) -> Self {
        self.inherited = inherited;
        self
    }

    /// The assets a chunk took over from the pure CSS chunks it imported, by
    /// preliminary file name: css-post's generateBundle adds a dropped
    /// chunk's `importedAssets` (its sheet's `url()` files) to each
    /// importer's with its `importedCss`, so `assets_of` lists them after
    /// the chunk's own.
    pub fn with_inherited_assets(
        mut self,
        inherited: std::collections::HashMap<String, Vec<String>>,
    ) -> Self {
        self.inherited_assets = inherited;
        self
    }

    /// The assets the emitter wrote for a module (`?url` imports, workers,
    /// a sheet's `url()`s), by module id, and every written asset with its
    /// source: Vite's `viteMetadata.importedAssets` and the manifest's asset
    /// rows, which rolldown's bundle never holds, as oj writes the files
    /// itself.
    pub fn with_assets(
        mut self,
        by_module: std::collections::HashMap<String, Vec<String>>,
        rows: Vec<(PathBuf, String)>,
    ) -> Self {
        self.assets_by_module = by_module;
        self.asset_rows = rows;
        self
    }

    /// The worker bundles' rows and emitted files (see the fields).
    pub fn with_workers(
        mut self,
        rows: Vec<(String, serde_json::Value)>,
        assets: std::collections::HashSet<String>,
    ) -> Self {
        self.worker_rows = rows;
        self.worker_assets = assets;
        self
    }

    /// The sheets of dropped pure CSS chunks that had no facade (see the field).
    pub fn with_pure_sheets(mut self, sheets: Vec<String>) -> Self {
        self.pure_sheets = sheets;
        self
    }

    /// The assets of `chunk`'s modules (Vite's `importedAssets`), each once:
    /// what the hooks left when they left any, else the records' own, then
    /// those it took over from pure CSS chunks (see `with_inherited_assets`).
    pub fn assets_of(&self, chunk: &rolldown_common::OutputChunk) -> Vec<String> {
        let mut files: Vec<String> = Vec::new();
        match self
            .chunk_metadata
            .get(chunk.filename.as_str())
            .filter(|(_, assets)| !assets.is_empty())
        {
            Some((_, assets)) => files.clone_from(assets),
            None => {
                for id in &chunk.module_ids {
                    for file in self.assets_by_module.get(id.as_str()).into_iter().flatten() {
                        if !files.contains(file) {
                            files.push(file.clone());
                        }
                    }
                }
            }
        }
        for file in self
            .inherited_assets
            .get(&chunk.preliminary_filename)
            .into_iter()
            .flatten()
        {
            if !files.contains(file) {
                files.push(file.clone());
            }
        }
        files
    }

    /// Every asset written, by source, as the manifest's rows list them.
    fn asset_rows(&self) -> Vec<(&PathBuf, &String)> {
        let mut rows: Vec<_> = self.asset_rows.iter().map(|(p, f)| (p, f)).collect();
        rows.sort();
        rows.dedup();
        rows
    }

    /// The sheets of `chunk`'s modules, in module order, each once, then
    /// those it took over from pure CSS chunks.
    pub fn of(&self, chunk: &rolldown_common::OutputChunk) -> Vec<String> {
        let mut files: Vec<String> = Vec::new();
        let hooks_left = self
            .chunk_metadata
            .get(chunk.filename.as_str())
            .filter(|(css, _)| !css.is_empty());
        if let Some((css, _)) = hooks_left {
            // The hooks' own list; what the chunk takes over from the pure
            // CSS chunks it imports follows (see `with_chunk_metadata`).
            files.clone_from(css);
        } else if self.by_module.is_empty() && self.inherited.is_empty() {
            return files;
        } else {
            for id in &chunk.module_ids {
                let id: &str = id.as_ref();
                // A `?url`, `?inline`, `?raw` or `?transform-only` module of
                // a sheet brings the chunk no sheet (see the emitter's
                // chunk_sheet).
                let query = id.split_once('?').map(|(_, q)| q).unwrap_or("");
                if query
                    .split('&')
                    .any(|p| matches!(p, "url" | "inline" | "raw" | "transform-only"))
                {
                    continue;
                }
                let path = Path::new(id.split(['?', '#']).next().unwrap_or(id));
                if let Some(file) = self.by_module.get(path) {
                    if !files.contains(file) {
                        files.push(file.clone());
                    }
                }
            }
        }
        for file in self
            .inherited
            .get(&chunk.preliminary_filename)
            .into_iter()
            .flatten()
        {
            if !files.contains(file) {
                files.push(file.clone());
            }
        }
        files
    }

    /// The sheets of `chunk`'s own modules alone, those it took over from
    /// pure CSS chunks left out.
    pub fn own_of(&self, chunk: &rolldown_common::OutputChunk) -> Vec<String> {
        let inherited = self
            .inherited
            .get(&chunk.preliminary_filename)
            .map(Vec::as_slice)
            .unwrap_or_default();
        self.of(chunk)
            .into_iter()
            .filter(|file| !inherited.contains(file))
            .collect()
    }

    fn rows(&self) -> Vec<(&PathBuf, &String)> {
        let mut rows: Vec<_> = self.by_module.iter().collect();
        rows.sort();
        rows
    }
}

/// The bundle as a `generateBundle` or `writeBundle` hook sees it (Rollup's
/// `OutputBundle`, by file name), written straight to JSON: a chunk's code
/// and an asset's source are borrowed into the text, never copied into a
/// value tree first. A large app's bundle is hundreds of MB of text, and
/// that copy sat on the build's peak memory, during the one hook that holds
/// the whole bundle at once.
struct BundleJson<'a> {
    bundle: &'a [rolldown_common::Output],
    /// The stylesheets oj wrote outside the bundle, which ride along as the
    /// assets Vite's css-post would have emitted, and every chunk's
    /// `viteMetadata` naming the sheets of the modules it holds.
    sheets: Option<&'a ChunkSheets>,
    /// A synthetic `.vite/manifest.json` asset, so a hook reads the build
    /// manifest from the bundle as it would under Vite with `build.manifest`.
    manifest: Option<String>,
    /// Whether a chunk's `code` and an asset's `source` are written; without
    /// them the host reads a text when a hook asks for it (see
    /// [`serialize_bundle_for_hooks`]).
    texts: bool,
}

impl std::fmt::Display for BundleJson<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&serde_json::to_string(self).map_err(|_| std::fmt::Error)?)
    }
}

/// One entry of [`BundleJson`].
enum BundleEntry<'a> {
    Output(&'a rolldown_common::Output),
    /// A stylesheet oj wrote, as Vite's css-post emits it: named after the
    /// sheet (a chunk's `index.css`, a `?url` import's `globals.css`), with
    /// no original file, and the hash marker still on the text (finalizeCss
    /// appends it; css-post's own generateBundle, a core plugin's, strips it
    /// after the user's "pre" hooks ran, so a hook re-emitting a sheet it
    /// appended to hashes the marker in).
    Sheet {
        file: &'a str,
        source: String,
    },
    /// A file the build wrote outside the bundle (see [`EmittedAssetEntry`]).
    Emitted(&'a EmittedAssetEntry),
    Manifest(&'a str),
}

impl serde::Serialize for BundleJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        // The bundle's own order, as rolldown's output lists it (the entry
        // first) and as a hook iterating Rollup's bundle object sees it: a
        // plugin ordering its output by that walk (a preload graph) keeps
        // its chunk hashes. A later entry under a name replaces the earlier
        // in place, a sheet never replaces a bundle file, and the manifest
        // comes last unless the bundle has one.
        let mut order: Vec<&str> = Vec::with_capacity(self.bundle.len() + 1);
        let mut entries: std::collections::HashMap<&str, BundleEntry<'_>> =
            std::collections::HashMap::with_capacity(self.bundle.len() + 1);
        for out in self.bundle {
            let key = out.filename();
            if entries.insert(key, BundleEntry::Output(out)).is_none() {
                order.push(key);
            }
        }
        if let Some(sheets) = self.sheets {
            for (file, source) in &sheets.sheet_assets {
                if !entries.contains_key(file.as_str()) {
                    entries.insert(
                        file,
                        BundleEntry::Sheet {
                            file,
                            source: sheet_text_for_hooks(source),
                        },
                    );
                    order.push(file);
                }
            }
            for asset in &sheets.emitted_assets {
                if !entries.contains_key(asset.file.as_str()) {
                    entries.insert(&asset.file, BundleEntry::Emitted(asset));
                    order.push(&asset.file);
                }
            }
        }
        if let Some(manifest) = &self.manifest {
            let key = ".vite/manifest.json";
            if entries
                .insert(key, BundleEntry::Manifest(manifest))
                .is_none()
            {
                order.push(key);
            }
        }
        let texts = self.texts;
        let mut map = serializer.serialize_map(Some(order.len()))?;
        for key in &order {
            let entry = &entries[key];
            match entry {
                BundleEntry::Output(rolldown_common::Output::Chunk(c)) => {
                    map.serialize_entry(
                        key,
                        &ChunkJson {
                            chunk: c,
                            sheets: self.sheets,
                            code: texts,
                        },
                    )?;
                }
                BundleEntry::Output(rolldown_common::Output::Asset(a)) => {
                    let source = match &a.source {
                        rolldown_common::StrOrBytes::Str(s) => Some(s.as_str()),
                        rolldown_common::StrOrBytes::Bytes(_) => None,
                    };
                    map.serialize_entry(
                        key,
                        &AssetJson {
                            file_name: a.filename.as_str(),
                            name: a.names.first().map(String::as_str),
                            names: a.names.iter().map(String::as_str).collect(),
                            original_file_names: &a.original_file_names,
                            source: texts.then_some(source),
                        },
                    )?;
                }
                BundleEntry::Sheet { file, source } => {
                    let name = sheet_asset_name(file);
                    let origins = self
                        .sheets
                        .and_then(|sheets| sheets.sheet_origins.get(*file))
                        .map_or(&[][..], Vec::as_slice);
                    map.serialize_entry(
                        key,
                        &AssetJson {
                            file_name: file,
                            name: Some(&name),
                            names: vec![&name],
                            original_file_names: origins,
                            source: texts.then_some(Some(source)),
                        },
                    )?;
                }
                BundleEntry::Emitted(asset) => {
                    // A binary file's source is read through the lookup
                    // (see [`serialize_bundle_for_hooks`]), as a bundle
                    // asset's is.
                    let source = std::str::from_utf8(&asset.source).ok();
                    map.serialize_entry(
                        key,
                        &AssetJson {
                            file_name: &asset.file,
                            name: asset.names.first().map(String::as_str),
                            names: asset.names.iter().map(String::as_str).collect(),
                            original_file_names: &asset.original_file_names,
                            source: texts.then_some(source),
                        },
                    )?;
                }
                BundleEntry::Manifest(manifest) => {
                    map.serialize_entry(
                        key,
                        &AssetJson {
                            file_name: ".vite/manifest.json",
                            name: Some("manifest.json"),
                            names: vec!["manifest.json"],
                            original_file_names: &[],
                            source: texts.then_some(Some(manifest)),
                        },
                    )?;
                }
            }
        }
        map.end()
    }
}

/// Rollup's `OutputChunk` as [`BundleJson`] writes it (fields in name order;
/// a hook reads them by name).
struct ChunkJson<'a> {
    chunk: &'a rolldown_common::OutputChunk,
    sheets: Option<&'a ChunkSheets>,
    /// Whether `code` is written (see [`BundleJson::texts`]).
    code: bool,
}

impl serde::Serialize for ChunkJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let c = self.chunk;
        let mut s = serializer.serialize_struct("OutputChunk", 15)?;
        if self.code {
            s.serialize_field("code", c.code.as_str())?;
        }
        s.serialize_field(
            "dynamicImports",
            &c.dynamic_imports
                .iter()
                .map(|i| i.as_str())
                .collect::<Vec<_>>(),
        )?;
        s.serialize_field(
            "exports",
            &c.exports.iter().map(|e| e.as_str()).collect::<Vec<_>>(),
        )?;
        s.serialize_field(
            "facadeModuleId",
            &c.facade_module_id.as_ref().map(|f| f.as_str()),
        )?;
        s.serialize_field("fileName", c.filename.as_str())?;
        s.serialize_field(
            "imports",
            &c.imports.iter().map(|i| i.as_str()).collect::<Vec<_>>(),
        )?;
        s.serialize_field("isDynamicEntry", &c.is_dynamic_entry)?;
        s.serialize_field("isEntry", &c.is_entry)?;
        s.serialize_field("map", &serde_json::Value::Null)?;
        s.serialize_field(
            "moduleIds",
            &c.module_ids.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
        )?;
        s.serialize_field("modules", &rendered_modules(&c.modules))?;
        s.serialize_field("name", c.name.as_str())?;
        s.serialize_field("sourcemapFileName", &c.sourcemap_filename)?;
        s.serialize_field("type", "chunk")?;
        // Vite's css plugin sets this on every chunk (Sets there: the plugin
        // host makes them so).
        let vite_metadata = self.sheets.map(|sheets| {
            serde_json::json!({ "importedCss": sheets.of(c), "importedAssets": sheets.assets_of(c) })
        });
        s.serialize_field("viteMetadata", &vite_metadata)?;
        s.end()
    }
}

/// Rollup's `OutputAsset` as [`BundleJson`] writes it. `original_file_names`
/// are the source paths the asset was emitted for, always an array
/// (`originalFileName` is its deprecated first entry, null when there is
/// none). `source` is written when the outer option is set (see
/// [`BundleJson::texts`]), null for a binary asset.
struct AssetJson<'a> {
    file_name: &'a str,
    name: Option<&'a str>,
    names: Vec<&'a str>,
    original_file_names: &'a [String],
    source: Option<Option<&'a str>>,
}

impl serde::Serialize for AssetJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("OutputAsset", 7)?;
        s.serialize_field("fileName", self.file_name)?;
        s.serialize_field("name", &self.name)?;
        s.serialize_field("names", &self.names)?;
        s.serialize_field("originalFileName", &self.original_file_names.first())?;
        s.serialize_field("originalFileNames", self.original_file_names)?;
        if let Some(source) = &self.source {
            s.serialize_field("source", source)?;
        }
        s.serialize_field("type", "asset")?;
        s.end()
    }
}

/// Vite's `viteHashUpdateMarker`: finalizeCss appends it to a sheet, so the
/// sheet's name hashes it (see `css_asset_hash`), and css-post's
/// generateBundle strips it from every CSS asset's text.
pub(crate) const VITE_HASH_UPDATE_MARKER: &str = "/*$vite$:1*/";

/// A CSS asset's text as css-post's generateBundle leaves it: the hash
/// marker gone.
pub(crate) fn strip_vite_hash_marker(file: &str, source: &str) -> String {
    if file.ends_with(".css") {
        source.replacen(VITE_HASH_UPDATE_MARKER, "", 1)
    } else {
        source.to_string()
    }
}

/// The name a written stylesheet was emitted under: its file name with the
/// hash taken out (`assets/globals-BX_FufQ8.css` was `globals.css`), as
/// @stylexjs/unplugin reads it back off an asset (getAssetBaseName).
pub(crate) fn sheet_asset_name(file: &str) -> String {
    let base = file.rsplit('/').next().unwrap_or(file);
    let Some(stem) = base.strip_suffix(".css") else {
        return base.to_string();
    };
    // rolldown's hash is eight characters of its base64 alphabet, `-` and
    // `_` included, so the split is eight from the end, not at a `-`.
    let is_hash = |h: &str| {
        h.len() >= 8
            && h.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    if stem.len() > 9 {
        let (name, hash) = stem.split_at(stem.len() - 9);
        if let Some(hash) = hash.strip_prefix('-') {
            if is_hash(hash) {
                return format!("{name}.css");
            }
        }
    }
    match stem.rsplit_once('-') {
        Some((name, hash)) if is_hash(hash) => format!("{name}.css"),
        _ => base.to_string(),
    }
}

/// The assets a generateBundle hook added to the bundle (`this.emitFile`
/// while the bundle is generated, or an entry of its own): rolldown writes
/// them with the rest.
fn added_bundle_assets(
    bundle: &[rolldown_common::Output],
    map: &serde_json::Map<String, serde_json::Value>,
) -> Vec<rolldown_common::Output> {
    use rolldown_common::{Output, OutputAsset, StrOrBytes};
    let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    map.iter()
        .filter(|(key, entry)| {
            entry.get("type").and_then(|t| t.as_str()) == Some("asset")
                && !bundle.iter().any(|out| out.filename() == key.as_str())
        })
        .filter_map(|(key, entry)| {
            let source = entry.get("source")?.as_str()?;
            // A binary source comes back in the lookup's marker form (a
            // hook re-emitting an image under another name).
            let source = match asset_source_from_hooks(source) {
                StrOrBytes::Str(text) => StrOrBytes::Str(strip_vite_hash_marker(key, &text)),
                bytes => bytes,
            };
            Some(Output::Asset(Arc::new(OutputAsset {
                names: strings(entry.get("names")),
                original_file_names: strings(entry.get("originalFileNames")),
                filename: key.as_str().into(),
                source,
            })))
        })
        .collect()
}

/// The hooks' edits to the bundle applied (code, fileName, source, added
/// and removed entries), leaving the entries `synthesized` names out of
/// what the hooks added (the bundle they saw carried them for oj's own
/// files: the stylesheets it wrote, the manifest); the bundle as the hooks
/// returned it, for a caller reading what else they did to those.
pub(crate) fn apply_bundle_mutations_except(
    bundle: &mut Vec<rolldown_common::Output>,
    json: &str,
    synthesized: impl Fn(&str) -> bool,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    use rolldown_common::Output;
    let Ok(map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json) else {
        return None;
    };
    let added: Vec<Output> = added_bundle_assets(bundle, &map)
        .into_iter()
        .filter(|out| out.filename() != ".vite/manifest.json" && !synthesized(out.filename()))
        .collect();
    // A plugin can delete a bundle entry (e.g. @crxjs removes its manifest JS
    // chunk and the input stub): any output whose filename no longer appears in
    // the returned bundle was removed.
    bundle.retain(|out| {
        let key = match out {
            Output::Chunk(c) => c.filename.as_str(),
            Output::Asset(a) => a.filename.as_str(),
        };
        map.contains_key(key)
    });
    for out in bundle.iter_mut() {
        match out {
            Output::Chunk(c) => {
                let Some(entry) = map.get(c.filename.as_str()) else {
                    continue;
                };
                if let Some(code) = entry.get("code").and_then(|x| x.as_str()) {
                    if c.code != code {
                        Arc::make_mut(c).code = code.to_string();
                    }
                }
                // A plugin can rename an output by mutating its `fileName`
                // (the map key stays the original name).
                if let Some(fname) = entry.get("fileName").and_then(|x| x.as_str()) {
                    if c.filename.as_str() != fname {
                        Arc::make_mut(c).filename = fname.into();
                    }
                }
            }
            Output::Asset(a) => {
                let Some(entry) = map.get(a.filename.as_str()) else {
                    continue;
                };
                if let Some(src) = entry.get("source").and_then(|x| x.as_str()) {
                    // A binary source comes back in the lookup's marker form.
                    let source = asset_source_from_hooks(src);
                    if a.source.as_bytes() != source.as_bytes() {
                        Arc::make_mut(a).source = source;
                    }
                }
                // A hook that emitted the same bytes again under another
                // name (a Worker plugin's module file, beside the `?url`
                // import of the file): rolldown dedupes the two into one
                // asset carrying both names, the original file names sorted.
                let listed = |key: &str| -> Vec<String> {
                    entry
                        .get(key)
                        .and_then(|v| v.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|s| s.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let names = listed("names");
                let originals = listed("originalFileNames");
                if names.iter().any(|n| !a.names.contains(n))
                    || originals.iter().any(|n| !a.original_file_names.contains(n))
                {
                    let asset = Arc::make_mut(a);
                    for name in names {
                        if !asset.names.contains(&name) {
                            asset.names.push(name);
                        }
                    }
                    for name in originals {
                        if !asset.original_file_names.contains(&name) {
                            asset.original_file_names.push(name);
                        }
                    }
                    asset.original_file_names.sort_unstable();
                }
                if let Some(fname) = entry.get("fileName").and_then(|x| x.as_str()) {
                    if a.filename.as_str() != fname {
                        Arc::make_mut(a).filename = fname.into();
                    }
                }
            }
        }
    }
    bundle.extend(added);
    Some(map)
}

/// The build's plugin host engine, for the first host the build spawns, by
/// app root (one process may build several apps: the tests do).
static BUILD_PREWARM: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, oj_server::plugins::HostPrewarm>>,
> = std::sync::LazyLock::new(Default::default);

/// Starts the plugin host's engine for a vite.config app and offers it to the
/// config's first evaluation, under the command line's inline config.
fn start_host_engine(
    root: &Path,
    config_file: Option<&Path>,
    cli: &CliOptions,
) -> Option<oj_server::plugins::HostPrewarm> {
    oj_server::plugins::set_cli_inline(root, cli.inline_config());
    match oj_server::plugins::plugin_source(root, config_file)? {
        oj_server::plugins::PluginSource::ViteConfig(_) => {}
        oj_server::plugins::PluginSource::OjPlugins(_) => return None,
    }
    let warm = PluginHost::prewarm(root, None)?;
    warm.offer_to_extraction(root);
    Some(warm)
}

/// The config and mode a build reads. Vite: `mode = inlineConfig.mode ||
/// config.mode || "production"`; when the config file itself names a mode
/// and the CLI did not, oj's own values are loaded again under that mode
/// (`.env.<mode>`), from the same evaluation.
fn load_build_config(
    root: &Path,
    cli_mode: Option<&str>,
    cli: &CliOptions,
) -> anyhow::Result<(oj_config::OjConfig, String)> {
    let mut mode_owned = cli_mode.unwrap_or("production").to_string();
    oj_env::check_mode(&mode_owned).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut config =
        oj_config::load_with(root, "build", &mode_owned).map_err(|e| anyhow::anyhow!("{e}"))?;
    if cli_mode.is_none() {
        oj_server::plugins::adopt_vite_config_values_default_mode(
            &mut config,
            root,
            cli.config.as_deref(),
            "build",
            &mode_owned,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        if let Some(m) = config.mode.clone().filter(|m| *m != mode_owned) {
            mode_owned = m;
            oj_env::check_mode(&mode_owned).map_err(|e| anyhow::anyhow!("{e}"))?;
            config = oj_config::load_with(root, "build", &mode_owned)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            oj_server::plugins::adopt_vite_config_values(
                &mut config,
                root,
                cli.config.as_deref(),
                "build",
                &mode_owned,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        }
    } else {
        oj_server::plugins::adopt_vite_config_values(
            &mut config,
            root,
            cli.config.as_deref(),
            "build",
            &mode_owned,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    }
    Ok((config, mode_owned))
}

/// The host a build started right after reading its config (see `build`),
/// by root, for the build step that asks for that environment's host.
type EarlyHosts = std::collections::HashMap<PathBuf, (String, Arc<PluginHost>)>;
static EARLY_BUILD_HOSTS: std::sync::LazyLock<std::sync::Mutex<EarlyHosts>> =
    std::sync::LazyLock::new(Default::default);

/// Where a build's plugins come from.
#[derive(Clone, Copy)]
enum PluginsFrom<'a> {
    /// `--config` when named, else `oj.plugins.mjs` beside the root, else a
    /// vite.config (`oj_server::plugins::plugin_source`).
    Probe(Option<&'a Path>),
    /// A package build's own module (`package.plugins`).
    File(&'a Path),
}

async fn user_plugin_host(
    plugins: PluginsFrom<'_>,
    root: &Path,
    base: &str,
    define: &serde_json::Value,
    environments: &serde_json::Value,
    env_name: &str,
    mode: &str,
) -> anyhow::Result<Option<Arc<PluginHost>>> {
    {
        let mut early = EARLY_BUILD_HOSTS.lock().unwrap_or_else(|e| e.into_inner());
        if early.get(root).is_some_and(|(env, _)| env == env_name) {
            return Ok(early.remove(root).map(|(_, host)| host));
        }
    }
    let source = match plugins {
        PluginsFrom::File(p) => oj_server::plugins::PluginSource::OjPlugins(p.to_path_buf()),
        PluginsFrom::Probe(config_file) => {
            match oj_server::plugins::plugin_source(root, config_file) {
                Some(source) => source,
                None => return Ok(None),
            }
        }
    };
    let (file, plugins_format, label) = match source {
        oj_server::plugins::PluginSource::OjPlugins(p) => {
            let label = p.strip_prefix(root).unwrap_or(&p).display().to_string();
            (p, "oj", label)
        }
        oj_server::plugins::PluginSource::ViteConfig(p) => (p, "vite", "vite.config".to_string()),
    };
    let config = serde_json::json!({
        "config": { "root": root.display().to_string(), "base": base, "mode": mode, "command": "build", "define": define, "environments": environments },
        "env": { "command": "build", "mode": mode },
        "environment": { "name": env_name, "mode": "build" },
        "pluginsFormat": plugins_format,
        // The command line's inline config, which the host's own resolve of
        // the file merges over it before the config hooks, as Vite's CLI
        // does (a host that takes the extraction's run over has it already).
        "cliInline": oj_server::plugins::cli_inline_config(root),
    })
    .to_string();
    // A config whose plugins cannot load fails the build, as in Vite.
    // A realm the config already ran in without a run to take over is no
    // host's: a fresh engine then.
    let warm = BUILD_PREWARM
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root)
        .filter(|_| oj_server::plugins::host_engine_reusable(root, "build", mode));
    let host = match warm {
        Some(warm) => PluginHost::spawn_prewarmed(root, &file, &config, warm).await,
        None => PluginHost::spawn(root, &file, &config, None).await,
    }
    .map_err(|e| anyhow::anyhow!("oj build ({env_name}): plugin host failed to start: {e}"))?;
    println!("oj build ({env_name}): plugins from {label}");
    Ok(Some(host))
}

// Vite (build.ts) closes the bundle in a `finally`, so a failed build still
// reaches every plugin's buildEnd (with the error) and closeBundle. rolldown
// runs them itself only when the scan fails; a failure past that (render,
// write) would skip them, so the host is told directly. Its closeBundle is
// idempotent, so the rolldown-driven call and this one do not double up.
async fn fail_with_plugin_hooks(
    err: anyhow::Error,
    host: &Option<Arc<PluginHost>>,
) -> anyhow::Error {
    if let Some(h) = host {
        let message = format!("{err:#}");
        if let Err(e) = h.build_end(Some(&message)).await {
            eprintln!("oj build: plugin buildEnd (after failure) failed:\n{e}");
        }
        if let Err(e) = h.close_bundle().await {
            eprintln!("oj build: plugin closeBundle (after failure) failed:\n{e}");
        }
    }
    err
}

// `define` entries the plugins' config() hooks returned; Vite merges them into
// config.define, so they join the build's define map (plugin value wins).
async fn plugin_config_defines(host: &Option<Arc<PluginHost>>) -> Vec<(String, String)> {
    match host {
        Some(h) => h.config_defines().await,
        None => Vec::new(),
    }
}

/// The env changes plugin `config()` hooks made (they write the host's private
/// `process.env`), layered over the startup snapshot in the build's defines.
async fn plugin_env_delta(host: &Option<Arc<PluginHost>>) -> Vec<(String, String)> {
    match host {
        Some(h) => h.env_delta().await.into_iter().collect(),
        None => Vec::new(),
    }
}

/// `oj build` command-line options that override the config file, as Vite's
/// CLI merges its `build.*` flags and `--base` over the resolved config.
#[derive(Debug, Default, Clone)]
pub struct CliOptions {
    pub out: Option<PathBuf>,
    pub ssr: Option<String>,
    /// `--emptyOutDir` (`Some(true)`), `--emptyOutDir false` (`Some(false)`:
    /// never emptied), or not given.
    pub empty_out_dir: Option<bool>,
    /// `--mode`, for the inline config the config hooks see.
    pub mode: Option<String>,
    pub base: Option<String>,
    pub assets_dir: Option<String>,
    pub assets_inline_limit: Option<u64>,
    pub target: Option<String>,
    /// `--sourcemap [true|false|inline|hidden]`
    pub sourcemap: Option<String>,
    /// `--minify [true|false|oxc|esbuild|terser]`
    pub minify: Option<String>,
    /// `--manifest [name]`
    pub manifest: Option<String>,
    /// `--ssrManifest [name]`
    pub ssr_manifest: Option<String>,
    pub watch: bool,
    /// `--config`, resolved against the app root.
    pub config: Option<PathBuf>,
}

impl CliOptions {
    /// The inline config Vite's CLI resolves a build under (cli.ts: `base`,
    /// and the build flags as `build.*`), which the config file's plugins see
    /// in their `config` hooks: Start's derives `environments.client.build.outDir`
    /// from `build.outDir`, so `--outDir` must reach it. Its values are
    /// cac's: a bare flag is `true`, `--sourcemap false` is converted to a
    /// boolean (cleanGlobalCLIOptions converts that one alone), every other
    /// value stays the string written (`--minify false` reaches the hooks as
    /// `"false"`; build.ts turns it into `false` after them).
    pub fn inline_config(&self) -> serde_json::Value {
        let mut build = serde_json::Map::new();
        let mut put = |key: &str, value: serde_json::Value| {
            build.insert(key.to_string(), value);
        };
        if let Some(out) = &self.out {
            put("outDir", out.display().to_string().into());
        }
        if let Some(d) = &self.assets_dir {
            put("assetsDir", d.clone().into());
        }
        if let Some(n) = self.assets_inline_limit {
            put("assetsInlineLimit", n.into());
        }
        if let Some(t) = &self.target {
            put("target", t.clone().into());
        }
        if let Some(s) = &self.sourcemap {
            put("sourcemap", cli_json(s));
        }
        for (key, value) in [
            ("ssr", &self.ssr),
            ("minify", &self.minify),
            ("manifest", &self.manifest),
            ("ssrManifest", &self.ssr_manifest),
        ] {
            if let Some(v) = value {
                put(
                    key,
                    if v == "true" {
                        true.into()
                    } else {
                        v.clone().into()
                    },
                );
            }
        }
        if let Some(empty) = self.empty_out_dir {
            put("emptyOutDir", empty.into());
        }
        let mut inline = serde_json::Map::new();
        if let Some(base) = &self.base {
            inline.insert("base".into(), base.clone().into());
        }
        // cli.ts passes `mode: options.mode`: a config hook reading
        // `config.mode` under `--mode staging` sees it.
        if let Some(mode) = &self.mode {
            inline.insert("mode".into(), mode.clone().into());
        }
        // Always an object, as cli.ts hands `build: buildOptions` with no
        // flag given: a config hook's `config.build.outDir` reads a field
        // of an empty object under Vite, not of undefined.
        inline.insert("build".into(), serde_json::Value::Object(build));
        serde_json::Value::Object(inline)
    }
}

/// `--sourcemap`'s value as the inline config's JSON: the one flag cli.ts
/// converts (`cleanGlobalCLIOptions`: `"true"` and `"false"` to booleans,
/// `inline`/`hidden` kept).
fn cli_json(v: &str) -> serde_json::Value {
    match v {
        "true" => true.into(),
        "false" => false.into(),
        s => s.into(),
    }
}

/// A build flag's value as cac leaves it: a bare `--flag` is `true` (clap's
/// default value for one), any value given stays the string written. So
/// `--manifest false` is a manifest named `false` (as under Vite, which
/// writes that file), `--minify false` the string build.ts turns off
/// (`flag_on`), `--ssr false` the entry `false`.
fn cli_bool_or_str(v: &str) -> oj_config::BoolOrString {
    match v {
        "true" => oj_config::BoolOrString::Bool(true),
        s => oj_config::BoolOrString::Str(s.to_string()),
    }
}

/// Layer the CLI options over a loaded config. Every build stage that reloads
/// the config (SSR, client entry, server functions) applies the same layer, so
/// `--base` and friends reach each of them.
fn apply_cli_options(config: &mut oj_config::OjConfig, cli: &CliOptions) {
    if let Some(base) = &cli.base {
        config.base = Some(base.clone());
    }
    let has_build_flags = cli.out.is_some()
        || cli.ssr.is_some()
        || cli.assets_dir.is_some()
        || cli.assets_inline_limit.is_some()
        || cli.target.is_some()
        || cli.sourcemap.is_some()
        || cli.minify.is_some()
        || cli.manifest.is_some()
        || cli.ssr_manifest.is_some()
        || cli.empty_out_dir.is_some();
    if !has_build_flags {
        return;
    }
    let b = config.build.get_or_insert_with(Default::default);
    if let Some(out) = &cli.out {
        b.out_dir = Some(out.display().to_string());
    }
    // `--ssr <entry>` is that entry; a bare `--ssr` is `build.ssr: true`
    // (every `rolldownOptions.input` entry).
    if let Some(entry) = &cli.ssr {
        b.ssr = Some(cli_bool_or_str(entry));
    }
    if let Some(d) = &cli.assets_dir {
        b.assets_dir = Some(d.clone());
    }
    if let Some(n) = cli.assets_inline_limit {
        b.assets_inline_limit = Some(n);
    }
    if let Some(t) = &cli.target {
        b.target = Some(oj_config::BuildTarget::Targets(
            oj_config::StringOrList::One(t.clone()),
        ));
    }
    if let Some(s) = &cli.sourcemap {
        b.sourcemap = Some(cli_bool_or_str(s));
    }
    if let Some(m) = &cli.minify {
        b.minify = Some(cli_bool_or_str(m));
    }
    if let Some(m) = &cli.manifest {
        b.manifest = Some(cli_bool_or_str(m));
    }
    if let Some(m) = &cli.ssr_manifest {
        b.ssr_manifest = Some(cli_bool_or_str(m));
    }
    if let Some(empty) = cli.empty_out_dir {
        b.empty_out_dir = Some(empty);
    }
}

/// `build.*` options oj accepts for compatibility but cannot honor; each is
/// named once so a config relying on it does not fail silently.
fn warn_unsupported_build_options(config: &oj_config::OjConfig) {
    let Some(b) = config.build.as_ref() else {
        return;
    };
    let warn = |what: &str, hint: &str| {
        eprintln!("oj build: (!) build.{what} is not supported by oj and is ignored. {hint}");
    };
    if b.write == Some(false) {
        warn("write: false", "oj always writes the bundle to outDir.");
    }
    if b.watch
        .as_ref()
        .is_some_and(|w| !w.is_null() && *w != serde_json::Value::Bool(false))
    {
        warn(
            "watch",
            "Run `oj build` again after changes, or use `oj dev`.",
        );
    }
    if b.license
        .as_ref()
        .is_some_and(|l| *l != serde_json::Value::Bool(false))
    {
        warn(
            "license",
            "No LICENSE file is emitted for the bundled dependencies.",
        );
    }
    if b.commonjs_options.is_some() {
        warn(
            "commonjsOptions",
            "rolldown handles CommonJS dependencies natively without configuration.",
        );
    }
    if matches!(&b.minify, Some(oj_config::BoolOrString::Str(m)) if m == "terser") {
        build_warning(terser_warning().to_string());
    }
}

/// The `package` section's builds, in order, each a library build under the
/// config [`oj_config::package_builds`] derives (tsdown's defaults) with the
/// command line's build flags over it.
async fn build_packages(
    root: &Path,
    config: &oj_config::OjConfig,
    mode: &str,
    rolldown: &tokio::runtime::Handle,
    cli: &CliOptions,
) -> anyhow::Result<()> {
    let builds = oj_config::package_builds(config, root)
        .map_err(|e| anyhow::anyhow!("oj.config: {e}"))?
        .unwrap_or_default();
    for pkg in &builds {
        let mut config = pkg.config.clone();
        apply_cli_options(&mut config, cli);
        let build_cfg = config.build.clone().unwrap_or_default();
        let lib = build_cfg
            .lib
            .clone()
            .ok_or_else(|| anyhow::anyhow!("package build without entries"))?;
        let out = PathBuf::from(build_cfg.out_dir.as_deref().unwrap_or("dist"));
        let out_dir = if out.is_absolute() {
            out
        } else {
            root.join(out)
        };
        let minify = oj_config::build_minify(&config);
        let sourcemap = oj_config::build_sourcemap(&config);
        let app_env = build_app_env(root, &config, mode)?;
        build_library(
            root,
            &out_dir,
            &config,
            lib,
            &app_env,
            minify,
            sourcemap,
            rolldown,
            cli,
            mode,
            Some(pkg),
        )
        .await?;
    }
    Ok(())
}

/// Vite runs its vite:terser plugin under `build.minify: "terser"` (and fails
/// without the package); oj has no terser and minifies with oxc instead.
fn terser_warning() -> &'static str {
    "oj build: (!) build.minify: \"terser\" is not supported by oj; the bundle is minified with oxc (Vite's default minifier) instead. build.terserOptions is ignored."
}

pub async fn build(
    root: PathBuf,
    cli_mode: Option<&str>,
    rolldown: &tokio::runtime::Handle,
    cli: CliOptions,
) -> anyhow::Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("app root not found: {}", root.display()))?;
    if cli.watch {
        bail!("oj build --watch is not supported yet; run `oj build` again after changes, or use `oj dev`");
    }
    // An oj.config with a `package` section is a package build: tsdown's
    // build of a published package, which adopts no vite.config of its own
    // accord (a `--config` file lends it its plugins, nothing else).
    {
        let mut mode = cli_mode.unwrap_or("production").to_string();
        oj_env::check_mode(&mode).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut own =
            oj_config::load_with(&root, "build", &mode).map_err(|e| anyhow::anyhow!("{e}"))?;
        if own.package.is_some() {
            // The config's own `mode` when the command line names none, as
            // load_build_config reads it: the config and the `.env.<mode>`
            // files are read again under it.
            if let Some(m) = own
                .mode
                .clone()
                .filter(|m| cli_mode.is_none() && *m != mode)
            {
                oj_env::check_mode(&m).map_err(|e| anyhow::anyhow!("{e}"))?;
                own =
                    oj_config::load_with(&root, "build", &m).map_err(|e| anyhow::anyhow!("{e}"))?;
                mode = m;
            }
            return build_packages(&root, &own, &mode, rolldown, &cli).await;
        }
    }
    // The plugin host's engine, before the config is read: a fresh evaluation
    // runs on it and the build's host takes the run over (the config and its
    // hooks run once, as in Vite).
    let warm = start_host_engine(&root, cli.config.as_deref(), &cli);
    // The offer ends with the config read, an early return included.
    struct Withdraw<'a>(&'a Path);
    impl Drop for Withdraw<'_> {
        fn drop(&mut self) {
            oj_server::plugins::withdraw_host_engine(self.0);
        }
    }
    let withdraw = Withdraw(&root);

    let (mut config, mut mode_owned) = load_build_config(&root, cli_mode, &cli)?;
    drop(withdraw);
    if let Some(warm) = warm {
        BUILD_PREWARM
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.clone(), warm);
    }
    apply_cli_options(&mut config, &cli);
    // Vite runs the configResolved hooks inside resolveConfig, on the config
    // the build then reads, so their edits are in it. The host starts now;
    // when it took the extraction's run over (which read the values before
    // them), it reads them again after the hooks, and the build reads those.
    // `--ssr` is layered into `build.ssr` (apply_cli_options); a library
    // build is a client build whatever `build.ssr` says (build.ts: the lib's
    // input comes first).
    let host_env = if config.build.as_ref().is_some_and(|b| b.lib.is_none())
        && oj_config::build_ssr_entries(&config)
            .ok()
            .flatten()
            .is_some()
    {
        "ssr"
    } else {
        "client"
    };
    let first_host = user_plugin_host(
        PluginsFrom::Probe(cli.config.as_deref()),
        &root,
        &if host_env == "ssr" {
            config.base.clone().unwrap_or_else(|| "/".into())
        } else {
            normalize_base(config.base.as_deref().unwrap_or("/"))
        },
        &serde_json::json!(config.define),
        &serde_json::json!(config.environments),
        host_env,
        &mode_owned,
    )
    .await?;
    if let Some(host) = &first_host {
        let reread = match host.resolved_values().await {
            Some(values) => oj_server::plugins::store_resolved_values(&root, &values),
            // A host of its own resolve: what a kept run stored goes.
            None => {
                oj_server::plugins::forget_kept_run(&root);
                false
            }
        };
        if reread {
            match load_build_config(&root, cli_mode, &cli) {
                Ok(read) => (config, mode_owned) = read,
                Err(e) => {
                    host.shutdown();
                    return Err(e);
                }
            }
            apply_cli_options(&mut config, &cli);
        }
        EARLY_BUILD_HOSTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.clone(), (host_env.to_string(), Arc::clone(host)));
    }
    warn_unsupported_build_options(&config);
    let mode: &str = &mode_owned;
    let build_cfg = config.build.clone().unwrap_or_default();
    let ro_opts = oj_config::rolldown_options(&config);
    let out = build_cfg
        .out_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("dist"));
    let out_dir = if out.is_absolute() {
        out
    } else {
        root.join(&out)
    };
    let minify = oj_config::build_minify(&config);
    let sourcemap = oj_config::build_sourcemap(&config);
    let empty_out_dir = build_cfg.empty_out_dir;
    let app_env = build_app_env(&root, &config, mode)?;
    let node_env = app_env.node_env().to_string();
    let is_production = app_env.is_production();

    // With both `build.lib` and `build.ssr` set, Vite builds the library
    // (build.ts resolves the lib's input ahead of `options.ssr`).
    if let Some(lib) = build_cfg.lib.clone() {
        return build_library(
            &root, &out_dir, &config, lib, &app_env, minify, sourcemap, rolldown, &cli, mode, None,
        )
        .await;
    }

    let ssr_entries = oj_config::build_ssr_entries(&config).map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(entries) = ssr_entries {
        return build_ssr_app(
            &root,
            &out_dir,
            &entries,
            mode,
            &config,
            &app_env,
            minify,
            sourcemap,
            build_cfg.prerender.clone(),
            empty_out_dir,
            &cli,
            rolldown,
        )
        .await;
    }

    let base = decoded_base(config.base.as_deref().unwrap_or("/"))?;
    // Vite's default file names live under `build.assetsDir` (`assets/[name]-[hash].js`,
    // `assets/[name]-[hash][extname]`); an explicit `output.*FileNames` wins.
    let assets_dir = oj_config::build_assets_dir(&config);
    let asset_names_pattern = ro_output_str(ro_opts, "assetFileNames")
        .unwrap_or_else(|| oj_config::assets_dir_path(&assets_dir, "[name]-[hash][extname]"));

    prepare_out_dir(&root, &out_dir, empty_out_dir)?;
    copy_public_into(&root, &config, &out_dir)?;

    let started = Instant::now();

    // Vite resolves the build entry as `rolldownOptions.input || index.html`,
    // where input is string | string[] | Record<name, path>. Each `.html`
    // entry is processed as a page (its `<script type=module>` become JS
    // inputs and the page is re-emitted); everything else is a direct entry.
    let ro_input = ro_opts
        .and_then(|r| r.get("input"))
        .filter(|v| !v.is_null());
    let named_inputs: Vec<(String, String)> = match ro_input {
        Some(v) => normalize_input_entries(v),
        None => vec![("index".to_string(), "index.html".to_string())],
    };
    if named_inputs.is_empty() {
        bail!("build.rollupOptions.input resolved to no entries");
    }

    // Before the pages: their `order: "pre"` transformIndexHtml hooks run as
    // each page is read.
    let plugin_host = user_plugin_host(
        PluginsFrom::Probe(cli.config.as_deref()),
        &root,
        &base,
        &serde_json::json!(config.define),
        &serde_json::json!(config.environments),
        "client",
        mode,
    )
    .await?;
    install_build_resolvers(&plugin_host, &root, &config, "client");
    // How the client's output URLs are written: under the base, or as the
    // config's `experimental.renderBuiltUrl` answers, per file and host.
    let built_urls = BuiltUrls::new(
        &base,
        plugin_host.as_ref(),
        oj_config::render_built_url_fn(&config),
        false,
    );
    // The client environment's output options as the plugin host resolved
    // them, the plugins' `outputOptions` hooks run: a chunk name pattern or
    // a chunk group's name that is a function runs in the host, as the
    // Start build's do. Without a host (no plugin to run) the config's
    // static values apply, and a function was warned about above.
    let host_facts = match &plugin_host {
        Some(host) => match host.start_facts().await {
            Ok(facts) => Some(crate::start_bundle::facts::Facts::from_json(&facts)),
            Err(e) => {
                eprintln!(
                    "oj build: (!) the plugin host could not read the output options ({e}); the config's static values apply"
                );
                None
            }
        },
        None => None,
    };
    let chunk_policy = match (&host_facts, &plugin_host) {
        (Some(facts), Some(host)) => Some(crate::start_bundle::chunks::chunk_policy(
            facts, host, false,
        )?),
        _ => None,
    };
    // A pattern the hooks set names the assets; a function cannot name the
    // sheets oj writes itself, so the default stands for it.
    let asset_names_pattern = match host_facts
        .as_ref()
        .and_then(|facts| facts.asset_file_names.as_ref())
    {
        Some(serde_json::Value::String(pattern)) => pattern.clone(),
        _ => asset_names_pattern,
    };
    // %VITE_*% / import.meta.env substitution (Vite's htmlEnvHook, the last
    // of the pre hooks): applied to each page as it is read, so a placeholder
    // inside an inline module script is replaced before the script is
    // bundled.
    let env_delta = plugin_env_delta(&plugin_host).await;
    let html_env = {
        let mut defines = app_env.import_meta_env_defines(
            oj_env::get(),
            &env_delta,
            &vite_base_url(config.base.as_deref().unwrap_or("/")),
            false,
        );
        defines.extend(oj_config::config_defines(&config));
        oj_env::html_env_map(&defines)
    };
    let public_dir = oj_config::public_dir(&config, &root);
    let mut html_docs: Vec<HtmlDoc> = Vec::new();
    let html_inline: Arc<Mutex<std::collections::HashMap<String, String>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let mut inputs: Vec<InputItem> = Vec::new();
    let mut seen_imports: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pages: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // Vite's build import analysis, the polyfill included, is es output only.
    let page_polyfill = oj_config::module_preload_polyfill(&config)
        && ro_output_overrides(ro_opts).format.is_none();
    // A page's `<link rel="stylesheet" href>` resolves as an import does
    // (html.ts: `this.resolve(url, id)`): a path from the page's directory
    // or the root, else through the build's resolver (`resolve.alias`,
    // tsconfig `paths`, a package). One that resolves to nothing stays on
    // the page, warned about once.
    let page_resolver =
        build_resolver(&root, &config, "client", oj_server::tsconfig_paths(&config));
    let aliases = oj_config::top_level_alias(&config);
    let resolve_stylesheet = |href: &str, html_dir: &Path| -> Option<PathBuf> {
        // The alias plugin's rewrite first (`@/theme.css` → `/src/theme.css`,
        // a root path as vite:resolve reads one), then the href as written.
        let aliased = aliases
            .iter()
            .find_map(|(find, replacement)| oj_resolver::alias::rewrite(find, replacement, href));
        for candidate in aliased.iter().map(String::as_str).chain([href]) {
            let direct = resolve_html_ref(candidate, html_dir, &root);
            if direct.is_file() {
                return Some(direct);
            }
        }
        page_resolver
            .as_ref()?
            .resolve(html_dir, href.trim())
            .ok()
            .filter(|p| p.is_file())
    };
    // html.ts leaves an asset attribute alone when its value names an
    // input of the object `input` (`namedOutput`), with or without a
    // leading slash.
    let named_output: Vec<String> = match ro_input {
        Some(serde_json::Value::Object(map)) => map.keys().cloned().collect(),
        _ => Vec::new(),
    };
    let push_input = |abs: &Path,
                      name: String,
                      inputs: &mut Vec<InputItem>,
                      seen: &mut std::collections::HashSet<String>| {
        let rel = abs.strip_prefix(&root).unwrap_or(abs);
        let import = format!("./{}", rel.display().to_string().replace('\\', "/"));
        if seen.insert(import.clone()) {
            inputs.push(InputItem {
                name: Some(name),
                import,
            });
        }
    };
    for (name, rel) in &named_inputs {
        let rel_path = Path::new(rel);
        let abs = if rel_path.is_absolute() {
            rel_path.to_path_buf()
        } else {
            root.join(rel)
        };
        if rel.ends_with(".html") {
            let content = match fs::read_to_string(&abs) {
                Ok(c) => c,
                Err(_) if ro_input.is_none() => bail!("no index.html in {}", root.display()),
                Err(e) => {
                    return Err(anyhow::Error::from(e))
                        .with_context(|| format!("build input HTML not found: {}", abs.display()));
                }
            };
            let page_rel = abs
                .strip_prefix(&root)
                .unwrap_or(&abs)
                .display()
                .to_string()
                .replace('\\', "/");
            // Vite's preImportMapHook, the first pre hook, reads the source
            // page: an import map after the first module script or
            // modulepreload link is warned about (the post hook moves it).
            if let Some(warning) = html_tags::import_map_order_warning(&content, &page_rel) {
                build_warning(warning);
            }
            // Vite's vite:build-html: the `order: "pre"` transformIndexHtml
            // hooks rewrite the source first, with `{ path, filename }`; the
            // page's scripts, styles and links are read from what they return.
            let content = match &plugin_host {
                Some(host) => {
                    let ctx = serde_json::json!({
                        "path": format!("/{}", abs.strip_prefix(&root).unwrap_or(&abs).display().to_string().replace('\\', "/")),
                        "filename": abs.display().to_string(),
                    })
                    .to_string();
                    host.transform_index_html_phase(&content, &ctx, "pre")
                        .await
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "plugin transformIndexHtml failed for {}:\n{e}",
                                abs.display()
                            )
                        })?
                }
                None => content,
            };
            let content = oj_env::replace_html_env(&content, &html_env);
            let html_dir = abs.parent().unwrap_or(&root).to_path_buf();
            let (content, inline) = externalize_inline_scripts(&content, &abs);
            for (_, id, body) in &inline {
                html_inline.lock().unwrap().insert(id.clone(), body.clone());
            }
            // A linked stylesheet that does not resolve stays on the page; a
            // module script naming a public file is not bundled (html.ts:
            // `isPublicFile`), its src gets the base when the page is written.
            let refs: Vec<PageRef> = html_tags::page_refs(&content, is_css_request)
                .into_iter()
                .filter(|r| match r {
                    PageRef::Style(href) => {
                        let resolved = resolve_stylesheet(href, &html_dir).is_some();
                        if !resolved {
                            build_warning(format!(
                                "\n{href} doesn't exist at build time, it will remain unchanged to be resolved at runtime"
                            ));
                        }
                        resolved
                    }
                    PageRef::Script { src, .. } => {
                        let clean = src.split(['?', '#']).next().unwrap_or(src);
                        !clean.strip_prefix('/').is_some_and(|rest| {
                            public_dir
                                .as_deref()
                                .and_then(|p| public_file(p, rest))
                                .is_some()
                        })
                    }
                })
                .collect();
            let ref_abs = |r: &PageRef| match r {
                PageRef::Script { src, .. } => match inline.iter().find(|(p, _, _)| p == src) {
                    Some((_, id, _)) => PathBuf::from(id),
                    None => resolve_html_ref(src, &html_dir, &root),
                },
                PageRef::Style(href) => resolve_stylesheet(href, &html_dir)
                    .unwrap_or_else(|| resolve_html_ref(href, &html_dir, &root)),
            };
            // html.ts's warnings as it walks the page: a `<script src>`
            // without the exact `type="module"` is left as written, and a
            // page mixing async and defer module scripts gets a defer entry.
            for warning in html_tags::classic_script_warnings(&content, &page_rel, |src| {
                let clean = src.split(['?', '#']).next().unwrap_or(src);
                clean.strip_prefix('/').is_some_and(|rest| {
                    public_dir
                        .as_deref()
                        .and_then(|p| public_file(p, rest))
                        .is_some()
                })
            }) {
                build_warning(warning);
            }
            let scripts: Vec<HtmlScript> = refs
                .iter()
                .filter_map(|r| match r {
                    PageRef::Script { src, .. } => Some(HtmlScript {
                        src: src.clone(),
                        abs: ref_abs(r),
                    }),
                    PageRef::Style(_) => None,
                })
                .collect();
            // html.ts counts every module script of the page (a public file's,
            // an external URL's and an inline one included) for the polyfill
            // and for the entry tag's `async`; only the bundled ones are the
            // proxy's imports.
            let module_scripts_async = html_tags::module_script_async_flags(&content);
            if let Some(warning) = html_tags::mixed_async_warning(
                &module_scripts_async,
                &abs.display().to_string().replace('\\', "/"),
            ) {
                build_warning(warning);
            }
            // The page itself is the rollup input, as in Vite: a proxy
            // module importing the modulepreload polyfill (when the page has
            // a module script) and then each module script and bundled
            // stylesheet in document order. Its entry chunk, and that chunk's
            // stylesheet, take the input's name: `index` for the default
            // index.html, the key of an object `input`, never a script's own
            // file name. A page with nothing to bundle is an input all the
            // same (Vite's html transform returns `''` for it): its empty
            // entry chunk leaves the bundle once the page is written (an
            // `isEntirelyImport` chunk, see below), and the page is emitted.
            {
                let mut proxy = String::new();
                if page_polyfill && !module_scripts_async.is_empty() {
                    proxy.push_str("import \"vite/modulepreload-polyfill\";\n");
                }
                for r in &refs {
                    proxy.push_str(&format!("import {:?};\n", ref_abs(r).to_string_lossy()));
                }
                pages.insert(abs.to_string_lossy().into_owned(), proxy);
                push_input(&abs, name.clone(), &mut inputs, &mut seen_imports);
            }
            let out_rel = if rel_path.is_absolute() {
                abs.strip_prefix(&root)
                    .unwrap_or(&abs)
                    .display()
                    .to_string()
                    .replace('\\', "/")
            } else {
                rel.replace('\\', "/")
            };
            html_docs.push(HtmlDoc {
                out_rel,
                src_html: content,
                scripts,
                refs,
                module_scripts_async,
                dir: html_dir,
                entry: Some(abs.clone()),
            });
        } else {
            if !abs.exists() {
                bail!("build input not found: {}", abs.display());
            }
            push_input(&abs, name.clone(), &mut inputs, &mut seen_imports);
        }
    }
    if inputs.is_empty() {
        bail!("build.rollupOptions.input resolved to no entries");
    }

    let collected_css: CollectedCss = Arc::new(Mutex::new(Vec::new()));
    let css_split = css_code_split_of(&config, "client");
    let sheets_record: SheetRecord = Arc::new(Mutex::new(Vec::new()));
    let sheet_registry: SharedSheetRegistry = Arc::default();
    let file_url_assets: FileUrlAssets = Arc::default();
    let worker_bundles: WorkerBundles = Arc::default();
    let plugin_defines = plugin_config_defines(&plugin_host).await;
    let emit = Arc::new(EmitState::new(root.to_path_buf()));
    let mut oj_plugins: Vec<SharedPluginable> = resolve_plugins(&root, &config);
    let stylex =
        oj_server::stylex::plugin_for(&root, &config, "build").map_err(|e| anyhow::anyhow!(e))?;
    if let Some(plugin) = &stylex {
        oj_plugins.push(crate::stylex_plugin::transform_for_build(plugin));
    }
    let out_ov = ro_output_overrides(ro_opts);
    // Vite's build import analysis (preload wrapping, polyfill) only applies to
    // es output; umd/iife/cjs bundles cannot use `import.meta.url`. The host
    // sets the modern flag at Vite's point in its renderChunk (after the
    // app's plugins, before esbuild's minify); without a host, this plugin
    // does.
    let es_output = out_ov.format.is_none();
    if es_output {
        let relative = is_relative_base(&base);
        // Under `experimental.renderBuiltUrl` the helper resolves each
        // dependency against the importer too, as under a relative base
        // (getPreloadCode: the deps might be relative to the chunk).
        let from_importer = relative || built_urls.renders();
        oj_plugins.push(Pluginable::new_shared(
            vite_preload::BuildImportAnalysisPlugin {
                preload_code: arcstr::ArcStr::from(vite_preload::preload_code(
                    &base,
                    oj_config::module_preload_polyfill(&config),
                    from_importer,
                )),
                is_relative_base: from_importer,
                host: plugin_host.clone(),
                host_renders: Default::default(),
            },
        ));
    }
    if let Some(host) = &plugin_host {
        oj_plugins.push(Pluginable::new_shared(
            OjUserPlugin::new(
                Arc::clone(host),
                Arc::clone(&emit),
                host.build_hook_plan().await,
                bundle_graph::jsx_config(&config),
            )
            .with_bundle_view(
                Arc::clone(&sheets_record),
                oj_config::build_manifest_name(&config).is_some(),
            ),
        ));
    }
    oj_plugins.extend(tsconfig_paths_plugin(
        root.as_ref(),
        &config,
        "client",
        false,
    ));
    oj_plugins.extend(dedupe_plugin(
        root.as_ref(),
        oj_config::environment_dedupe(&config, "client"),
    ));
    let client_minify =
        oj_config::environment_build_bool(&config, "client", "minify").unwrap_or(minify);
    // The minifier the client's setting names (an environment's `true` is
    // Vite's default, rolldown's own).
    let client_minifier = match (client_minify, oj_config::build_minifier(&config)) {
        (false, _) => oj_config::Minifier::Off,
        (true, oj_config::Minifier::Off) => oj_config::Minifier::Oxc,
        (true, minifier) => minifier,
    };
    let client_define: Vec<(String, String)> = {
        let mut pairs: Vec<(String, String)> = process_env_defines(&node_env);
        pairs.push(import_meta_hot_define());
        pairs.extend(app_env.import_meta_env_defines(
            oj_env::get(),
            &env_delta,
            &vite_base_url(config.base.as_deref().unwrap_or("/")),
            false,
        ));
        // Vite's define for a bundled environment: a key the env has not is
        // `undefined`, so a branch on it is dead, its `import()` with it.
        pairs.push(("import.meta.env.*".into(), "undefined".into()));
        pairs.extend(oj_config::config_defines(&config));
        pairs.extend(oj_config::environment_defines(&config, "client"));
        pairs.extend(plugin_defines);
        // Later layers win, and an `import.meta.env.X` they define joins the
        // `import.meta.env` object, as Vite's define plugin folds the user's
        // env defines into the object it replaces `import.meta.env` with.
        oj_env::fold_env_keys_into_object(pairs)
    };
    // Vite's vite:oxc slot (see [`ViteOxcSlot`]). Vite runs it between the
    // "pre" plugins and the normal ones; the plain build hosts the app's
    // plugins as one, so it runs after them all, where rolldown's own
    // TypeScript transform ran until now (the Start build places it as Vite
    // does).
    // Vite's resolver answers a Node builtin a browser bundle imports with
    // the `__vite-browser-external` stub (a warning, not a failure), and an
    // import nothing resolves that a package lists as an optional peer
    // dependency with a throwing module; rolldown alone reports both
    // unresolved. The Start build carries the same two plugins.
    oj_plugins.push(Pluginable::new_shared(
        crate::start_bundle::shims::NodeBuiltinShims::new(is_production),
    ));
    oj_plugins.push(Pluginable::new_shared(
        crate::start_bundle::side_effects::ViteSideEffects {
            root: root.clone(),
            is_production,
        },
    ));
    oj_plugins.push(Pluginable::new_shared(ViteOxcSlot {
        lower: Arc::new(
            crate::start_bundle::vite_transform::ViteTransform::new(
                root.to_path_buf(),
                false,
                transform_options(&config, is_production, "client").unwrap_or_default(),
            )
            .with_jsx_inject(config.jsx_inject())
            // vite:oxc's filters as the environment resolved them (`oxc`,
            // `oxc: false`, a plugin's Fast Refresh include), when a host
            // read them; the default filter otherwise.
            .with_filters(host_facts.as_ref().and_then(|f| f.oxc_filters.as_ref())),
        ),
        sourcemap: sourcemap_type(sourcemap).is_some(),
    }));
    oj_plugins.push(Pluginable::new_shared(OjCssPlugin {
        collected: Arc::clone(&collected_css),
        root: root.to_path_buf(),
        routes_id: routes_module_id(&root),
        has_postcss: oj_server::has_postcss_config(&root),
        inline_limit: assets_inline_limit_of(&config),
        client: true,
        resolve: css_resolve_of(&root, &config, "client", is_production),
        base: decoded_base(config.base.as_deref().unwrap_or("/"))?,
        urls: Arc::clone(&built_urls),
        host: plugin_host.clone(),
        css_transform_enabled: Arc::new(tokio::sync::OnceCell::new()),
        css: Arc::new(css_only_config(config.css.clone())),
        json: oj_config::json_options(&config),
        glob_paths: glob_paths_resolver(&root, &config, "client"),
        html_inline: Arc::clone(&html_inline),
        worker: Some(Arc::new(WorkerBundleOpts {
            config: config.clone(),
            is_production,
            define: client_define.clone(),
            minifier: client_minifier,
            assets_dir: assets_dir.clone(),
            sourcemap: env_sourcemap(&config, "client", sourcemap),
            host: plugin_host.clone(),
            oxc_filters: host_facts.as_ref().and_then(|f| f.oxc_filters.clone()),
        })),
        worker_bundles: Arc::clone(&worker_bundles),
        worker_chain: Default::default(),
        pages: Arc::new(pages),
        chunk_css_hashing: css_split.then(|| (out_dir.clone(), asset_names_pattern.clone())),
        url_sheets: Some((out_dir.clone(), asset_names_pattern.clone())),
        sheet_registry: Some(Arc::clone(&sheet_registry)),
        url_postfixes: Default::default(),
        file_url_assets: Arc::clone(&file_url_assets),
        emit: Some(Arc::clone(&emit)),
        sheets_record: Some(Arc::clone(&sheets_record)),
        rendered: Default::default(),
    }));
    oj_plugins.push(Pluginable::new_shared(ViteLoadFallback));
    let sourcemap_ov = ro_sourcemap_options(ro_opts);
    let mut bundler = BundlerBuilder::default()
        .with_plugins(oj_plugins)
        .with_options(BundlerOptions {
            input: Some(inputs),
            // Vite's app build: `preserveEntrySignatures: false` (a library
            // keeps them strict, an SSR build allows extension), unless the
            // config's rolldownOptions say otherwise (Vite spreads them over).
            preserve_entry_signatures: Some(
                ro_opts
                    .and_then(|o| o.get("preserveEntrySignatures"))
                    .and_then(preserve_entry_signatures_of)
                    .unwrap_or(rolldown_common::PreserveEntrySignatures::False),
            ),
            transform: transform_options(&config, is_production, "client"),
            code_splitting: if out_ov.inline_dynamic_imports {
                Some(rolldown_common::CodeSplittingMode::Bool(false))
            } else {
                chunk_policy
                    .as_ref()
                    .and_then(|policy| policy.code_splitting.clone())
                    .or_else(|| manual_chunks(ro_opts, &root))
            },
            format: out_ov.format,
            banner: addon_option(out_ov.banner),
            footer: addon_option(out_ov.footer),
            intro: addon_option(out_ov.intro),
            outro: addon_option(out_ov.outro),
            globals: out_ov
                .globals
                .map(|g| rolldown_common::GlobalsOutputOption::FxHashMap(g.into_iter().collect())),
            paths: out_ov
                .paths
                .map(|p| rolldown_common::PathsOutputOption::FxHashMap(p.into_iter().collect())),
            name: out_ov.name,
            extend: out_ov.extend,
            exports: out_ov.exports,
            hash_characters: out_ov.hash_characters,
            external_live_bindings: out_ov.external_live_bindings,
            keep_names: out_ov.keep_names,
            treeshake: ro_treeshake(ro_opts),
            // Vite sets `preserveEntrySignatures: false` for app builds; oj keeps
            // rolldown's exports-only default because plugin-emitted chunks (crx
            // pages, scripts) rely on their entry exports surviving.
            cwd: Some(root.clone()),
            dir: Some(out_dir.display().to_string()),
            resolve: rolldown_resolve_for(&root, &config, "client", is_production),
            tsconfig: build_tsconfig(&config),
            entry_filenames: Some(client_file_names(
                "entryFileNames",
                host_facts
                    .as_ref()
                    .and_then(|f| f.entry_file_names.as_ref()),
                plugin_host.as_ref(),
                ro_opts,
                &assets_dir,
            )),
            chunk_filenames: Some(client_file_names(
                "chunkFileNames",
                host_facts
                    .as_ref()
                    .and_then(|f| f.chunk_file_names.as_ref()),
                plugin_host.as_ref(),
                ro_opts,
                &assets_dir,
            )),
            asset_filenames: Some(asset_names_pattern.clone().into()),
            external: {
                // The config's externals, as rolldown matches them (a URL
                // import rolldown externalizes itself, once no plugin's
                // resolveId took it, as under Vite).
                let patterns = ro_external(ro_opts);
                (!patterns.is_empty()).then(|| rolldown::IsExternal::StringOrRegex(patterns))
            },
            // Under `build.minify: "esbuild"` Vite hands rolldown `minify:
            // false` and the host's vite:esbuild-transpile minifies each chunk
            // in renderChunk; rolldown's own minifier on top would minify twice.
            // `output.minify` still overrides it, as under any minifier.
            minify: Some(ro_output_minify(
                out_ov.minify.as_ref(),
                match client_minifier {
                    oj_config::Minifier::Esbuild => rolldown_common::RawMinifyOptions::Bool(false),
                    _ => rolldown_minify(client_minify),
                },
            )),
            sourcemap: env_sourcemap(&config, "client", sourcemap),
            sourcemap_ignore_list: sourcemap_ov.ignore_list,
            sourcemap_debug_ids: sourcemap_ov.debug_ids,
            sourcemap_base_url: sourcemap_ov.base_url,
            sourcemap_exclude_sources: sourcemap_ov.exclude_sources,
            define: Some(client_define.into_iter().collect()),
            comments: Some(vite_output_comments_with(
                client_minify,
                false,
                out_ov.comments.as_ref(),
            )),
            top_level_var: Some(true),
            experimental: Some(rolldown_common::ExperimentalOptions {
                chunk_optimization: chunk_policy
                    .as_ref()
                    .and_then(|policy| policy.chunk_optimization)
                    .or_else(|| chunk_optimization_option(ro_opts)),
                ..vite_mode_experimental()
            }),
            ..Default::default()
        })
        .build()
        .map_err(rolldown_failure!("rolldown init failed"))?;

    let mut output = match on_rolldown(rolldown, bundler.write()).await {
        Ok(output) => output,
        Err(errs) => {
            let detail = errs
                .into_vec()
                .iter()
                .map(|e| e.to_diagnostic().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            return Err(fail_with_plugin_hooks(
                anyhow::anyhow!("build failed:\n{detail}"),
                &plugin_host,
            )
            .await);
        }
    };
    on_rolldown(rolldown, bundler.close())
        .await
        .map_err(|errs| anyhow::anyhow!("close failed:\n{errs:?}"))?;
    strip_css_hash_markers(&mut output, &out_dir)?;

    let unresolved: Vec<String> = output
        .warnings
        .iter()
        .filter(|warning| warning.kind().to_string() == "UNRESOLVED_IMPORT")
        .map(|warning| warning.to_string())
        .collect();
    if !unresolved.is_empty() {
        // Vite fails the build on an unresolved import and writes nothing. rolldown
        // has already written the bundle by the time its diagnostics are readable, so
        // drop the partial output so a failed build never leaves a broken bundle
        // behind. Only under the same containment rule that emptied the directory at
        // build start: an outDir outside root (or the user's emptyOutDir: false) was
        // never oj's to clear, and a failed build must not start clearing it.
        if out_dir_emptiable(&root, &out_dir, empty_out_dir, false) {
            let _ = empty_dir_keep_git(&out_dir);
            // Nothing written means no directory either (like Vite); remove_dir is
            // non-recursive, so a kept .git simply leaves it in place.
            let _ = fs::remove_dir(&out_dir);
        }
        bail!(
            "build failed: unresolved imports:\n{}\n\nThis is most likely unintended because it can break your application at runtime.\nIf you do want to externalize a module explicitly, add it to `build.rollupOptions.external`.",
            unresolved.join("\n")
        );
    }

    if let Some(host) = &plugin_host {
        if let Err(e) = host.build_end(None).await {
            bail!("plugin buildEnd failed:\n{e}");
        }
        // CSS a plugin routed through the vite:css-post shim (e.g. UnoCSS's
        // generated utilities) joins the build's stylesheet output. For a
        // module oj compiled, it replaces that module's sheet, as vite:css-post
        // keeps one per module (UnoCSS's layer placeholders).
        for (id, css) in host.get_plugin_css().await {
            let src = if id.is_empty() {
                root.join("__plugin_css__").display().to_string()
            } else {
                id.split(['?', '#']).next().unwrap_or(&id).to_string()
            };
            let mut collected = collected_css.lock().unwrap();
            match collected.iter_mut().find(|(k, _)| **k == *src) {
                Some(entry) => entry.1 = css.into(),
                None => collected.push((src.into(), css.into())),
            }
        }
        match host.emitted_files().await {
            Ok(files) => {
                for file in files {
                    let dest = out_dir.join(&file.file_name);
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&dest, &file.source)?;
                }
            }
            Err(e) => eprintln!("oj build: plugin emitFile collection failed: {e}"),
        }
    }

    for warning in &output.warnings {
        if format!("{warning:?}").contains("SOURCEMAP_BROKEN") {
            continue;
        }
        eprintln!("oj build warning: {warning:?}");
    }

    let mut emitted: Vec<(String, usize)> = Vec::new();
    let has_postcss = oj_server::has_postcss_config(&root);
    let link_css_transform_enabled: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::new();
    let link_css_resolve = css_resolve_of(&root, &config, "client", is_production);
    let link_css_config = css_only_config(config.css.clone());
    // The assets rolldown emitted, by content: a url() asset of the same
    // bytes is that file (vite:asset emits both through emitFile, which
    // dedups by source hash).
    let known_assets: std::collections::HashMap<String, String> = output
        .assets
        .iter()
        .filter_map(|out| match out {
            rolldown_common::Output::Asset(asset) => Some((
                content_hash(asset.source.as_bytes()),
                asset.filename.to_string(),
            )),
            _ => None,
        })
        .collect();
    let rolldown_files: std::collections::HashSet<String> = output
        .assets
        .iter()
        .filter_map(|out| match out {
            rolldown_common::Output::Asset(asset) => Some(asset.filename.to_string()),
            _ => None,
        })
        .collect();
    let css_asset_opts = CssAssetOpts {
        inline_limit: assets_inline_limit_of(&config),
        asset_names: Some(asset_names_pattern.as_str()),
        resolve: link_css_resolve.as_ref(),
        known_assets: Some(&known_assets),
        url_base: None,
        urls: Some(&built_urls),
        host: None,
        emitter: None,
    };
    let mut manifest_entries: Vec<ManifestEntry> = Vec::new();
    let mut manifest_assets: Vec<ManifestAsset> = Vec::new();
    let mut imports_map: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut entry_files: Vec<String> = Vec::new();
    let mut facade_to_file: std::collections::HashMap<PathBuf, String> =
        std::collections::HashMap::new();
    for asset in &output.assets {
        if let rolldown_common::Output::Chunk(chunk) = asset {
            let filename = chunk.filename.to_string();
            emitted.push((filename.clone(), chunk.code.len()));
            imports_map.insert(
                filename.clone(),
                chunk.imports.iter().map(|i| i.to_string()).collect(),
            );
            // A chunk with a facade module (an entry or a dynamic entry) is
            // keyed by that module's path; a shared chunk by `_<filename>`
            // (Vite's manifest shape).
            let src = chunk_source_key(chunk.facade_module_id.as_ref().map(|f| f.as_ref()), &root);
            let key = src.clone().unwrap_or_else(|| {
                format!(
                    "_{}",
                    Path::new(&filename)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&filename)
                )
            });
            manifest_entries.push(ManifestEntry {
                key,
                name: chunk.name.to_string(),
                file: filename.clone(),
                src,
                is_entry: chunk.is_entry,
                is_dynamic_entry: chunk.is_dynamic_entry,
                imports: chunk.imports.iter().map(|i| i.to_string()).collect(),
                dynamic_imports: chunk
                    .dynamic_imports
                    .iter()
                    .map(|i| i.to_string())
                    .collect(),
                css: Vec::new(),
                assets: Vec::new(),
            });
            if chunk.is_entry {
                entry_files.push(filename.clone());
                if let Some(facade) = &chunk.facade_module_id {
                    facade_to_file.insert(PathBuf::from(facade.as_ref()), filename.clone());
                }
            }
        } else if let rolldown_common::Output::Asset(asset) = asset {
            emitted.push((asset.filename.to_string(), asset.source.as_bytes().len()));
        }
    }

    // The StyleX plugin's sheet joins the first stylesheet the build emits.
    let mut stylex_css = match &stylex {
        Some(plugin) => crate::stylex_plugin::stylesheet(plugin, &root)?,
        None => None,
    };
    // Non-split CSS is one combined stylesheet linked from every page.
    let combined_css_name: Option<String> = if !css_split {
        let css_entries = collected_css.lock().unwrap().clone();
        if css_entries.is_empty() {
            None
        } else {
            let css_entries = css_bundle_order(&output.assets, css_entries);
            let mut seen_assets: std::collections::HashMap<PathBuf, String> =
                std::collections::HashMap::new();
            let combined: String = css_entries
                .iter()
                .map(|(src, css)| {
                    let dir = Path::new(&**src)
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| root.to_path_buf());
                    rebase_css_urls(
                        css,
                        &dir,
                        &out_dir,
                        &base,
                        // css-post's generateBundle resolves the one sheet's
                        // urls as `style.css` (its cssBundleName).
                        CssAssetOpts {
                            host: Some(UrlHost {
                                id: "style.css",
                                kind: HostKind::Css,
                            }),
                            ..css_asset_opts
                        },
                        &mut emitted,
                        &mut seen_assets,
                    )
                })
                .collect::<Vec<_>>()
                .concat();
            let mut combined = chunk_css_asset(&combined, &css_asset_opts.resolve)?;
            // Named before the StyleX sheet joins it, as Vite names the asset
            // before the plugin's generateBundle appends to it.
            let hash = css_asset_hash(&combined);
            // Vite emits the bundle from the generateBundle that strips the
            // hash marker off every other sheet, too late to be stripped.
            combined.push_str(VITE_CSS_HASH_MARKER);
            let combined = append_stylex(combined, stylex_css.take().as_deref());
            let css_name = render_asset_name(css_asset_opts.asset_names, "style", &hash, "css");
            if let Some(parent) = out_dir.join(&css_name).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(out_dir.join(&css_name), &combined)?;
            emitted.push((css_name.clone(), combined.len()));
            // Vite emits the one sheet with `originalFileName: "style.css"`, so
            // its manifest row is `style.css`, and no chunk lists it under
            // `css` (css-post records nothing on the chunks in this mode).
            if !manifest_assets.iter().any(|r| r.key == "style.css") {
                manifest_assets.push(ManifestAsset::plain(
                    "style.css".to_string(),
                    css_name.clone(),
                ));
            }
            Some(css_name)
        }
    } else {
        None
    };
    // Split CSS is emitted once for the whole bundle; each page then links the
    // stylesheets of its own entry chunks (a page-relative href when the base is
    // relative).
    let mut chunk_css_assets: Vec<(String, Vec<String>)> = Vec::new();
    let mut chunk_css: Vec<(String, String)> = if css_split {
        emit_split_css_files(
            &output,
            &collected_css,
            &out_dir,
            &root,
            &base,
            css_asset_opts,
            &sheet_registry,
            &rolldown_files,
            &mut emitted,
            &mut manifest_entries,
            &mut manifest_assets,
            &mut stylex_css,
            &mut chunk_css_assets,
        )?
    } else {
        Vec::new()
    };
    let css_sources: std::collections::HashSet<String> = collected_css
        .lock()
        .unwrap()
        .iter()
        .map(|(src, _)| src.to_string())
        .collect();
    let removed_pure = drop_pure_css_chunks(
        &mut output,
        &out_dir,
        &root,
        &css_sources,
        css_split,
        &mut imports_map,
        &mut chunk_css,
        &mut chunk_css_assets,
        &mut manifest_entries,
        &mut manifest_assets,
    )?;
    emitted.retain(|(name, _)| !removed_pure.contains_key(name));
    write_stylex_fallback(&out_dir, stylex_css, &mut emitted)?;
    let mut all_sync_chunks: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    // Pages a plugin emitted as `.html` chunks during the build are rendered
    // here alongside the statically-resolved input pages.
    {
        let mut emitted_pages = emit.html_docs.lock().unwrap();
        html_docs.append(&mut emitted_pages);
    }

    // Page script entries across all documents: the only chunks that get the
    // modulepreload polyfill (a worker or plugin-emitted entry has no document).
    let mut page_entry_files: Vec<String> = Vec::new();
    let chunk_code: std::collections::HashMap<String, &str> = output
        .assets
        .iter()
        .filter_map(|o| match o {
            rolldown_common::Output::Chunk(c) => Some((c.filename.to_string(), c.code.as_str())),
            _ => None,
        })
        .collect();
    // Entry chunks their page loads through their imports instead: removed
    // from the output once every page is written.
    let mut inlined_entries: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // Vite's build transformIndexHtml ctx (html.ts) carries the output bundle
    // and the page's entry chunk; serialized once for every page, and not at
    // all when no plugin has the hook (the bundle JSON carries every chunk's
    // full code).
    let html_hook_on = match &plugin_host {
        Some(host) => host.has_transform_index_html().await,
        None => false,
    };
    let html_bundle: Option<serde_json::Value> = if html_hook_on {
        serde_json::from_str(&serialize_bundle(&output.assets)).ok()
    } else {
        None
    };
    // Each page's referenced assets (their emitted files), by the page's entry
    // chunk: the manifest's rows and the page row's `assets`.
    let mut page_html_assets: Vec<(String, HtmlAssets)> = Vec::new();
    for doc in &html_docs {
        // An input page had its `%ENV%` placeholders replaced as it was read
        // (Vite's htmlEnvHook is a pre hook); a plugin-emitted page gets them
        // here.
        let mut rewritten_html = if doc.entry.is_some() {
            doc.src_html.clone()
        } else {
            oj_env::replace_html_env(&doc.src_html, &html_env)
        };
        let page_base = page_base(&base, &doc.out_rel);
        let page_urls = PageUrls {
            urls: &built_urls,
            page: &doc.out_rel,
            page_base: &page_base,
        };
        let html_dir = &doc.dir;
        let mut html_assets: HtmlAssets = Vec::new();
        // Rewrite the page's module scripts to its hashed entry chunk and
        // collect the page's own entry chunks (for modulepreload and split
        // CSS). A built page is one entry, so its first module script loads
        // that chunk and the others go, as Vite's build-html does.
        let mut doc_entry_files: Vec<String> = Vec::new();
        // The tags injectToHead writes for the page's entry chunk, once its
        // other assets are rewritten.
        let mut entry_tags: Vec<Tag> = Vec::new();
        match doc.entry.as_ref().and_then(|e| facade_to_file.get(e)) {
            Some(file) => {
                rewritten_html = html_tags::strip_page_refs(&rewritten_html, &doc.refs);
                let is_async = doc.module_scripts_async.iter().all(|a| *a);
                let imports = imported_chunks(file, &imports_map);
                // Vite's inlined entry: a chunk of nothing but side-effect
                // imports (a page whose scripts only pull in CSS and shared
                // chunks) is not emitted; the page loads what it imports.
                if chunk_code.get(file).is_some_and(|c| is_entirely_import(c)) {
                    inlined_entries.insert(file.clone());
                    // An external import is loaded by its own URL.
                    entry_tags.extend(imports.iter().map(|c| {
                        let src = match chunk_code.contains_key(c) {
                            true => page_urls.asset(c),
                            false => c.clone(),
                        };
                        Tag::script(src, is_async)
                    }));
                } else {
                    entry_tags.push(Tag::script(page_urls.asset(file), is_async));
                    if oj_config::module_preload_links(&config) {
                        entry_tags.extend(
                            imports
                                .iter()
                                .filter(|c| chunk_code.contains_key(*c))
                                .map(|c| Tag::modulepreload(page_urls.asset(c))),
                        );
                    }
                }
                entry_tags.extend(
                    page_css_files(&chunk_css, file, &imports_map)
                        .into_iter()
                        .map(|css| Tag::stylesheet(page_urls.asset(css))),
                );
                doc_entry_files.push(file.clone());
            }
            None => {
                for s in &doc.scripts {
                    if let Some(file) = facade_to_file.get(&s.abs) {
                        let out_src = page_urls.asset(file);
                        rewritten_html = rewritten_html.replace(&s.src, &out_src);
                        rewritten_html = add_script_crossorigin(&rewritten_html, &out_src);
                        doc_entry_files.push(file.clone());
                    }
                }
                let mut preloads: std::collections::BTreeSet<&str> =
                    std::collections::BTreeSet::new();
                for entry in &doc_entry_files {
                    preloads.extend(transitive_imports(entry, &imports_map));
                }
                if oj_config::module_preload_links(&config) {
                    entry_tags.extend(
                        preloads
                            .iter()
                            .map(|f| Tag::modulepreload(page_urls.asset(f))),
                    );
                }
                for entry in &doc_entry_files {
                    entry_tags.extend(
                        page_css_files(&chunk_css, entry, &imports_map)
                            .into_iter()
                            .map(|css| Tag::stylesheet(page_urls.asset(css))),
                    );
                }
            }
        }
        page_entry_files.extend(doc_entry_files.iter().cloned());
        for entry in &doc_entry_files {
            all_sync_chunks.insert(entry.clone());
            all_sync_chunks.extend(
                transitive_imports(entry, &imports_map)
                    .into_iter()
                    .map(str::to_string),
            );
        }

        // A plugin-emitted page's `<link rel="stylesheet" href>` to a local file
        // goes through the same pipeline as an imported stylesheet (Sass/
        // PostCSS/Tailwind, lightningcss, url() assets) and is emitted hashed.
        // An input page's are its entry's imports, or (`media`, `disabled`)
        // plain assets, as in Vite.
        if doc.entry.is_none() {
            let mut seen_link_assets: std::collections::HashMap<PathBuf, String> =
                std::collections::HashMap::new();
            for href in stylesheet_hrefs(&doc.src_html) {
                let src = resolve_html_ref(&href, &doc.dir, &root);
                if !src.is_file() {
                    continue;
                }
                let src_str = src.to_string_lossy().into_owned();
                let out = compile_stylesheet(
                    &root,
                    &plugin_host,
                    &link_css_transform_enabled,
                    has_postcss,
                    &link_css_config,
                    &link_css_resolve,
                    &src_str,
                    &src_str,
                    None,
                )
                .await
                .with_context(|| format!("stylesheet {href} linked from {}", doc.out_rel))?;
                let dir = src
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| root.clone());
                let link_host = format!(
                    "{}.css",
                    src.file_stem().and_then(|s| s.to_str()).unwrap_or("style")
                );
                let css = rebase_css_urls(
                    &out.css,
                    &dir,
                    &out_dir,
                    &base,
                    CssAssetOpts {
                        host: Some(UrlHost {
                            id: &link_host,
                            kind: HostKind::Css,
                        }),
                        ..css_asset_opts
                    },
                    &mut emitted,
                    &mut seen_link_assets,
                )
                .into_owned();
                let hash = css_asset_hash(&css);
                let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("style");
                let name = render_asset_name(
                    css_asset_opts.asset_names,
                    &sanitize_asset_name(stem),
                    &hash,
                    "css",
                );
                let dest = out_dir.join(&name);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&dest, &css)?;
                emitted.push((name.clone(), css.len()));
                push_css_manifest_row(&mut manifest_assets, &root, &src_str, &name);
                let href_url = built_urls.as_text(
                    &name,
                    UrlKind::Asset,
                    page_urls.host(),
                    || with_base(&name, &base),
                    || with_base(&name, &base),
                );
                rewritten_html = rewrite_link_hrefs(&rewritten_html, &href, &href_url);
            }
        }

        // A `<script src>` naming a public file gets the base (html.ts: a
        // module one is not bundled, its src rewritten); one marked
        // `vite-ignore` is left as written (the rewrite sits in html.ts's
        // `else` of the ignore check), the marker alone removed.
        rewritten_html = rewrite_script_srcs(&rewritten_html, |src| {
            let (clean, query) = src.split_at(src.find(['?', '#']).unwrap_or(src.len()));
            let rest = clean.strip_prefix('/')?;
            public_file(public_dir.as_deref()?, rest)?;
            Some(partial_encode_uri_path(&format!(
                "{}{query}",
                page_urls.public(clean)
            )))
        });
        // The `vite-ignore` marker leaves the page's scripts (the element
        // stays as written otherwise).
        rewritten_html = strip_script_vite_ignore(&rewritten_html);
        // Every other asset the page references by attribute (img src/srcset,
        // link icon/manifest href, video/audio/source/track, meta og:image...)
        // is emitted hashed or inlined, and a publicDir reference gets the base
        // prefix, as Vite's build-html plugin does.
        let mut seen_html_assets: std::collections::HashMap<PathBuf, String> =
            std::collections::HashMap::new();
        rewritten_html =
            rewrite_html_asset_attrs(&rewritten_html, |tag, tag_name, _attr, value, srcset| {
                let mut one = |url: &str| {
                    html_asset_url(
                        tag,
                        tag_name,
                        url,
                        srcset,
                        html_dir,
                        &root,
                        public_dir.as_deref(),
                        &named_output,
                        &out_dir,
                        page_urls,
                        css_asset_opts,
                        &mut emitted,
                        &mut seen_html_assets,
                        &mut html_assets,
                    )
                };
                if srcset {
                    rewrite_srcset(value, one)
                } else {
                    one(value)
                }
            });
        // `import("./x")` in a classic inline script names an asset too
        // (html.ts: extractImportExpressionFromClassicScript): a public file
        // under the base, a source file emitted (or inlined).
        rewritten_html = rewrite_classic_script_imports(&rewritten_html, |url| {
            let (clean, query) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
            if let Some(rest) = clean.strip_prefix('/') {
                if public_dir
                    .as_deref()
                    .and_then(|p| public_file(p, rest))
                    .is_some()
                {
                    return Some(partial_encode_uri_path(&format!(
                        "{}{query}",
                        page_urls.public(clean)
                    )));
                }
            }
            if is_excluded_html_url(url) {
                return None;
            }
            let abs = resolve_html_ref(clean, html_dir, &root);
            if !abs.is_file() {
                return None;
            }
            // The emitted URL keeps the whole postfix (`?v=1#x`), as
            // vite:asset's fileUrlMetadata records it.
            emit_html_asset(
                &abs,
                query,
                &root,
                &out_dir,
                page_urls,
                css_asset_opts,
                false,
                &mut emitted,
                &mut seen_html_assets,
                &mut html_assets,
            )
            .map(|u| partial_encode_uri_path(&u))
        });
        // `<style>` bodies and `style=""` attributes with a url go through
        // the CSS pipeline (Vite's `?html-proxy&inline-css` modules).
        rewritten_html = transform_inline_styles(
            &rewritten_html,
            html_dir,
            &root,
            &plugin_host,
            has_postcss,
            &config.css,
            &link_css_resolve,
            &out_dir,
            page_urls,
            css_asset_opts,
            &mut emitted,
            &mut seen_html_assets,
            &mut html_assets,
        )
        .await
        .with_context(|| format!("inline styles of {}", doc.out_rel))?;
        // An inlined entry's too: its chunk leaves the bundle, but every
        // asset the page emitted keeps its manifest row (rolldown's manifest
        // keys every named asset by its `originalFileName`).
        if let Some(entry) = doc_entry_files.first() {
            if !html_assets.is_empty() {
                page_html_assets.push((entry.clone(), html_assets));
            }
        }

        rewritten_html = html_tags::inject_to_head(&rewritten_html, &entry_tags);
        if let Some(css_name) = &combined_css_name {
            let link = Tag::stylesheet(page_urls.asset(css_name));
            rewritten_html = html_tags::inject_to_head(&rewritten_html, &[link]);
        }

        if let Some(host) = plugin_host.as_ref().filter(|_| html_hook_on) {
            // Vite (html.ts): `{ path: "/" + relative path, filename: <source
            // html>, bundle, chunk }`, and a throwing hook fails the build.
            let page_file = doc
                .dir
                .join(Path::new(&doc.out_rel).file_name().unwrap_or_default());
            let chunk = html_bundle
                .as_ref()
                .zip(doc_entry_files.first())
                .and_then(|(b, f)| b.get(f.as_str()).cloned())
                .unwrap_or(serde_json::Value::Null);
            let ctx = serde_json::json!({
                "path": format!("/{}", doc.out_rel),
                "filename": page_file.display().to_string(),
                "bundle": html_bundle.clone().unwrap_or(serde_json::Value::Object(Default::default())),
                "chunk": chunk,
            })
            .to_string();
            // The "pre" hooks ran on the source as it was read.
            rewritten_html = host
                .transform_index_html_phase(&rewritten_html, &ctx, "post")
                .await
                .map_err(|e| {
                    anyhow::anyhow!("plugin transformIndexHtml failed for {}:\n{e}", doc.out_rel)
                })?;
        }
        // Vite's post hooks: the import map ahead of the first module script.
        rewritten_html = move_import_map(&rewritten_html);
        if let Some(nonce) = oj_config::html_csp_nonce(&config) {
            rewritten_html = oj_server::inject_csp_nonce(&rewritten_html, &nonce);
        }
        let dest = out_dir.join(&doc.out_rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        emitted.push((doc.out_rel.clone(), rewritten_html.len()));
        fs::write(&dest, rewritten_html)?;
    }

    // After the pages: build-html's generateBundle (the pages' assets on
    // their entries' `importedAssets`, the inlined entries out of the
    // bundle) runs before vite:ssr-manifest's.
    if let Some(name) = oj_config::ssr_manifest_name(&config) {
        let manifest = ssr_manifest(
            &output,
            &root,
            &base,
            &chunk_css,
            &imports_map,
            &file_url_assets.lock().unwrap().clone(),
            &page_html_assets,
            &inlined_entries,
        );
        let dest = out_dir.join(&name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&manifest)?;
        emitted.push((name.clone(), json.len()));
        fs::write(&dest, json)?;
    }

    // Inlined entries are not emitted (Vite deletes them from the bundle once
    // their pages load their imports instead).
    for file in &inlined_entries {
        let _ = fs::remove_file(out_dir.join(file));
        let _ = fs::remove_file(out_dir.join(format!("{file}.map")));
    }
    emitted.retain(|(name, _)| !inlined_entries.contains(name));
    manifest_entries.retain(|e| !inlined_entries.contains(&e.file));

    // Vite's build import analysis: each wrapped `import()` gets its preload
    // list, so a lazy chunk's own dependencies and stylesheets load in
    // parallel (and its CSS is applied before it runs).
    if es_output {
        apply_preload_helper(
            &output,
            &out_dir,
            &built_urls,
            &imports_map,
            &chunk_css,
            &removed_pure,
            oj_config::module_preload_links(&config),
        )?;
    }
    // A `renderBuiltUrl` that threw, or answered a runtime expression for a
    // sheet or a page, fails the build as under Vite (the sites that asked
    // could only record it).
    if let Some(failure) = built_urls.failure() {
        bail!("{failure}");
    }

    // Vite writes the manifest only when `build.manifest` is set (a name or `true`).
    if let Some(name) = oj_config::build_manifest_name(&config) {
        let file_url_assets = file_url_assets.lock().unwrap().clone();
        manifest_asset_rows(
            &output.assets,
            &file_url_assets,
            &mut manifest_entries,
            &mut manifest_assets,
        );
        // A chunk sheet's url() assets follow the chunk's imported ones, as
        // css-post adds them to the Set in renderChunk, after vite:asset's.
        for (file, assets) in &chunk_css_assets {
            if let Some(entry) = manifest_entries.iter_mut().find(|e| e.file == *file) {
                for asset in assets {
                    if !entry.assets.contains(asset) {
                        entry.assets.push(asset.clone());
                    }
                }
            }
        }
        // Then the page's own (build-html's generateBundle), each with a row
        // keyed by its source (vite:asset's `originalFileName`).
        for (file, assets) in &page_html_assets {
            for (source, asset) in assets {
                if !manifest_entries.iter().any(|e| e.key == *source)
                    && !manifest_assets.iter().any(|r| r.key == *source)
                {
                    manifest_assets.push(ManifestAsset::plain(source.clone(), asset.clone()));
                }
                if let Some(entry) = manifest_entries.iter_mut().find(|e| e.file == *file) {
                    if !entry.assets.contains(asset) {
                        entry.assets.push(asset.clone());
                    }
                }
            }
        }
        // The worker bundles' rows follow, as Vite's worker cache appends them.
        let written: std::collections::HashSet<&str> =
            emitted.iter().map(|(file, _)| file.as_str()).collect();
        let worker_rows =
            worker_manifest_rows(&worker_bundles, &written, |file| written.contains(file));
        let dest = out_dir.join(&name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &dest,
            serde_json::to_string_pretty(&build_manifest_with_workers(
                &manifest_entries,
                &manifest_assets,
                &worker_rows,
            ))?,
        )?;
    }

    println!("{} build: {}", oj_server::oj_brand(), out_dir.display());
    print_build_report(
        &BuildReport {
            root: &root,
            out_dir: &out_dir,
            report_gzip: oj_config::build_report_compressed_size(&config),
            modules: module_count(&output),
            // Vite's reporter: with minification on and no lib, a chunk over
            // `build.chunkSizeWarningLimit` kB gets the code-splitting hint.
            chunk_limit: client_minify
                .then(|| oj_config::build_chunk_size_warning_limit(&config) as usize),
            started,
        },
        &mut emitted,
    );
    Ok(())
}

/// What the build log reports, as Vite 8's native reporter
/// (rolldown_plugin_vite_reporter) prints it.
struct BuildReport<'a> {
    root: &'a Path,
    out_dir: &'a Path,
    /// `build.reportCompressedSize`: the gzip column.
    report_gzip: bool,
    /// The `✓ N modules transformed.` count.
    modules: usize,
    /// `build.chunkSizeWarningLimit` in kB when the large-chunk warning is
    /// on (a minified app build).
    chunk_limit: Option<usize>,
    started: Instant,
}

/// The modules the bundle rendered, across its chunks (Vite counts its
/// transform hook's calls).
fn module_count(output: &rolldown::BundleOutput) -> usize {
    let mut ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for out in &output.assets {
        if let rolldown_common::Output::Chunk(chunk) = out {
            ids.extend(chunk.modules.keys.iter().map(|m| m.as_ref()));
        }
    }
    ids.len()
}

/// Vite's build log after the bundle is written: the module count, the
/// reporter's table ([`format_build_report`]) and the time, then the
/// large-chunk warning on stderr.
fn print_build_report(report: &BuildReport<'_>, emitted: &mut Vec<(String, usize)>) {
    println!("✓ {} modules transformed.", report.modules);
    println!("rendering chunks...");
    if report.report_gzip {
        println!("computing gzip size...");
    }
    print!("{}", format_build_report(report, emitted));
    println!("\n✓ built in {}", display_time(report.started.elapsed()));
    if let Some(limit) = report.chunk_limit {
        if emitted.iter().any(|(name, size)| {
            is_js_output(name) && !name.ends_with(".map") && size.div_ceil(1000) > limit
        }) {
            eprintln!("{}", chunk_size_warning(limit));
        }
    }
}

/// `displayTime` (Vite's utils): milliseconds under a second, seconds with
/// two decimals under a minute, minutes and seconds beyond.
fn display_time(elapsed: std::time::Duration) -> String {
    let ms = elapsed.as_millis();
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let seconds = ms as f64 / 1000.0;
    if seconds < 60.0 {
        return format!("{seconds:.2}s");
    }
    let minutes = (seconds / 60.0).floor();
    let rest = seconds - minutes * 60.0;
    if rest == 0.0 {
        format!("{minutes}m")
    } else {
        format!("{minutes}m {rest:.2}s")
    }
}

/// A chunk's file (rolldown's reporter lists every chunk in the JS group,
/// whatever its extension): the extensions a bundle's chunks take.
fn is_js_output(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "js" | "mjs" | "cjs"))
}

/// rolldown_plugin_vite_reporter's writeBundle table: the files in three
/// groups, assets, then stylesheets, then chunks, each ascending by size; a
/// row is the output directory (dimmed under a TTY: `dist/`), the name
/// padded to the longest plus two, the size as [`display_size`] right-aligned
/// to the widest, ` │ gzip: ` for a chunk, a sheet or a compressible asset
/// (`.html .json .svg .txt .xml .xhtml .wasm`) under `reportCompressedSize`,
/// and ` │ map: ` for a chunk whose source map is a file of the bundle. A
/// `.map` file has no row of its own.
fn format_build_report(report: &BuildReport<'_>, emitted: &mut Vec<(String, usize)>) -> String {
    const COMPRESSIBLE_ASSETS: [&str; 7] =
        [".html", ".json", ".svg", ".txt", ".xml", ".xhtml", ".wasm"];
    #[derive(PartialEq, Eq, Clone, Copy)]
    enum Group {
        Assets,
        Css,
        Js,
    }
    struct Row<'a> {
        name: &'a str,
        size: usize,
        group: Group,
        map_size: Option<usize>,
        gzip: Option<usize>,
    }
    emitted.sort_by_key(|e| std::cmp::Reverse(e.1));
    emitted.dedup();
    let map_sizes: std::collections::HashMap<&str, usize> = emitted
        .iter()
        .filter_map(|(name, size)| Some((name.strip_suffix(".map")?, *size)))
        .collect();
    let mut rows: Vec<Row> = Vec::new();
    for (name, size) in emitted.iter() {
        if name.ends_with(".map") {
            continue;
        }
        let group = if is_js_output(name) {
            Group::Js
        } else if name.ends_with(".css") {
            Group::Css
        } else {
            Group::Assets
        };
        let compressible =
            group != Group::Assets || COMPRESSIBLE_ASSETS.iter().any(|ext| name.ends_with(ext));
        let gzip = (report.report_gzip && compressible)
            .then(|| {
                fs::read(report.out_dir.join(name))
                    .ok()
                    .map(|data| gzip_size(&data))
            })
            .flatten();
        rows.push(Row {
            name,
            size: *size,
            group,
            map_size: (group == Group::Js)
                .then(|| map_sizes.get(name.as_str()).copied())
                .flatten(),
            gzip,
        });
    }
    let longest = rows.iter().map(|r| r.name.len()).max().unwrap_or(0);
    let size_pad = display_size(rows.iter().map(|r| r.size).max().unwrap_or(0)).len();
    let map_pad = display_size(rows.iter().filter_map(|r| r.map_size).max().unwrap_or(0)).len();
    let gzip_pad = display_size(rows.iter().filter_map(|r| r.gzip).max().unwrap_or(0)).len();
    let out_dir = report
        .out_dir
        .strip_prefix(report.root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| report.out_dir.to_string_lossy().replace('\\', "/"));
    let mut out = String::new();
    for group in [Group::Assets, Group::Css, Group::Js] {
        let mut in_group: Vec<&Row> = rows.iter().filter(|r| r.group == group).collect();
        in_group.sort_by_key(|r| r.size);
        for row in in_group {
            out.push_str(&out_dir);
            out.push('/');
            // Under a TTY the assets directory is a dimmed prefix of its own
            // and the name after it is padded to the same column; the plain
            // text is the same either way.
            out.push_str(&format!("{:pad$}", row.name, pad = longest + 2));
            out.push_str(&format!("{:>size_pad$}", display_size(row.size)));
            if let Some(gzip) = row.gzip {
                out.push_str(&format!(" │ gzip: {:>gzip_pad$}", display_size(gzip)));
            }
            if let Some(map) = row.map_size {
                out.push_str(&format!(" │ map: {:>map_pad$}", display_size(map)));
            }
            out.push('\n');
        }
    }
    out
}

/// The reporter's size: bytes over 1000 with two decimals and a thousands
/// separator, as `12,345.67 kB`.
fn display_size(size: usize) -> String {
    let (quotient, remainder) = (size / 1000, (size % 1000) / 10);
    let digits = quotient.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i != 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{grouped}.{remainder:02} kB")
}

fn gzip_size(data: &[u8]) -> usize {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    if enc.write_all(data).is_err() {
        return 0;
    }
    enc.finish().map(|v| v.len()).unwrap_or(0)
}

/// rolldown's vite reporter's warning for a chunk over
/// `build.chunkSizeWarningLimit` kB (`len.div_ceil(1000) > limit`).
fn chunk_size_warning(limit_kb: usize) -> String {
    format!(
        "\n(!) Some chunks are larger than {limit_kb} kB after minification. Consider:\n\
         - Using dynamic import() to code-split the application\n\
         - Use build.rolldownOptions.output.codeSplitting to improve chunking: https://rolldown.rs/reference/OutputOptions.codeSplitting\n\
         - Adjust chunk size limit for this warning via build.chunkSizeWarningLimit."
    )
}

fn human_bytes(bytes: usize) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}kB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

fn module_script_srcs(html: &str) -> Vec<String> {
    scan_attrs(html, "<script", "src")
        .into_iter()
        .filter(|src| oj_server::html_entry_src(src).is_some())
        .collect()
}

#[derive(Debug)]
struct HtmlScript {
    src: String,
    abs: PathBuf,
}

#[derive(Debug)]
struct HtmlDoc {
    out_rel: String,
    src_html: String,
    scripts: Vec<HtmlScript>,
    /// What the page's entry imports, which leave the built page (Vite's
    /// build-html moves them into the entry chunk's tags).
    refs: Vec<PageRef>,
    /// The `async` of every module script on the page, in document order,
    /// the ones the bundle leaves alone (public, external) included: the
    /// entry tag is `async` when all of them are (html.ts
    /// `everyScriptIsAsync`).
    module_scripts_async: Vec<bool>,
    /// Directory of the source page; relative `<link href>`s resolve against it.
    dir: PathBuf,
    /// The page as the build's input (its proxy module's id); None for a page
    /// a plugin emitted, whose scripts are entries of their own.
    entry: Option<PathBuf>,
}

/// Inline `<script type="module">…</script>` blocks (no `src`, a text child,
/// a blank one included, as html.ts takes any `childNodes`): the byte range
/// of the whole element, its body, whether it is `async`, and Vite's
/// `inlineModuleIndex` for it (see [`html_tags::InlineScript`]). The `type`
/// must read exactly `module` (quoted any way, or not at all).
fn inline_module_scripts(html: &str) -> Vec<(usize, usize, String, bool, usize)> {
    html_tags::inline_module_scripts(html)
        .into_iter()
        .map(|s| (s.start, s.end, s.body.to_string(), s.is_async, s.index))
        .collect()
}

/// Vite's html-proxy: each inline module script becomes its own entry
/// (`<page>?html-proxy&index=N.js`, N its `inlineModuleIndex`, whose
/// relative imports resolve against the page's directory) and the tag is
/// rewritten to a `src` placeholder that the post-bundle HTML rewrite
/// replaces with the hashed chunk. Returns the rewritten html and
/// `(placeholder src, virtual id, body)` per script.
fn externalize_inline_scripts(
    html: &str,
    html_abs: &Path,
) -> (String, Vec<(String, String, String)>) {
    let blocks = inline_module_scripts(html);
    if blocks.is_empty() {
        return (html.to_string(), Vec::new());
    }
    let mut out = html.to_string();
    let mut entries = Vec::new();
    for (start, end, body, is_async, n) in blocks.iter().rev() {
        let placeholder = format!("/@oj-inline/{n}.js");
        let id = format!("{}?html-proxy&index={n}.js", html_abs.display());
        out.replace_range(
            *start..*end,
            &format!(
                "<script type=\"module\"{} src=\"{placeholder}\"></script>",
                if *is_async { " async" } else { "" }
            ),
        );
        entries.push((placeholder, id, body.clone()));
    }
    entries.reverse();
    (out, entries)
}

/// `href`s of `<link rel="stylesheet">` tags that name a local file (relative or
/// root-absolute), in document order.
fn stylesheet_hrefs(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (start, _) in html.match_indices("<link") {
        let Some(end) = html[start..].find('>') else {
            continue;
        };
        let tag = &html[start..start + end];
        // Quoted or unquoted attributes, any case (html_attr is the shared parser).
        if !html_attr(tag, "rel").is_some_and(|v| v.eq_ignore_ascii_case("stylesheet")) {
            continue;
        }
        let Some(href) = html_attr(tag, "href") else {
            continue;
        };
        if href.is_empty()
            || href.starts_with("http://")
            || href.starts_with("https://")
            || href.starts_with("//")
            || href.starts_with("data:")
        {
            continue;
        }
        out.push(href.to_string());
    }
    out
}

fn normalize_input_entries(input: &serde_json::Value) -> Vec<(String, String)> {
    let name_of = |p: &str| {
        Path::new(p)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("index")
            .to_string()
    };
    match input {
        serde_json::Value::String(s) => vec![(name_of(s), s.clone())],
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| (name_of(s), s.to_string()))
            .collect(),
        serde_json::Value::Object(map) => map
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect(),
        _ => Vec::new(),
    }
}

fn resolve_html_ref(src: &str, html_dir: &Path, root: &Path) -> PathBuf {
    let s = src.trim();
    let s = s.strip_prefix("./").unwrap_or(s);
    let joined = match s.strip_prefix('/') {
        Some(rest) => root.join(rest),
        None => html_dir.join(s),
    };
    // Lexically resolve `..` so a page-relative `../src/x.js` matches the
    // normalized facade id rolldown reports for the chunk (and its `<script>`
    // tag gets rewritten).
    normalize_path(&joined)
}

/// A path with its `.` and `..` components resolved lexically (no
/// filesystem), as a module id rolldown reports.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Vite emits every entry `<script type="module">` with `crossorigin` (module
/// scripts fetch in CORS mode anyway, and only a crossorigin tag can be
/// preloaded with `<link rel="preload">`); add it to the tag whose `src` is
/// `src` unless the page already set it.
fn add_script_crossorigin(html: &str, src: &str) -> String {
    let mut out = String::with_capacity(html.len() + 16);
    let mut rest = html;
    while let Some(start) = rest.find("<script") {
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        let tag = &rest[start..start + end];
        let has_src = html_attr(tag, "src") == Some(src);
        out.push_str(&rest[..start + end]);
        if has_src && !has_bare_attr(tag, "crossorigin") && html_attr(tag, "crossorigin").is_none()
        {
            out.push_str(" crossorigin");
        }
        rest = &rest[start + end..];
    }
    out.push_str(rest);
    out
}

/// Vite's isEntirelyImport: the chunk is only whitespace, comments and
/// side-effect `import "x";` statements (false negatives are fine).
fn is_entirely_import(code: &str) -> bool {
    let b = code.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if code[i..].starts_with("/*") {
            match code[i + 2..].find("*/") {
                Some(e) => i += 2 + e + 2,
                None => return false,
            }
        } else if code[i..].starts_with("//") {
            i = code[i..].find('\n').map_or(b.len(), |e| i + e + 1);
        } else if code[i..].starts_with("import") {
            i += "import".len();
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let Some(&quote) = b.get(i).filter(|q| **q == b'"' || **q == b'\'') else {
                return false;
            };
            i += 1;
            loop {
                match b.get(i) {
                    None | Some(b'\n') => return false,
                    Some(b'\\') => i += 2,
                    Some(c) if *c == quote => {
                        i += 1;
                        break;
                    }
                    Some(_) => i += 1,
                }
            }
            while i < b.len() && b[i].is_ascii_whitespace() && b[i] != b'\n' {
                i += 1;
            }
            while b.get(i) == Some(&b';') {
                i += 1;
            }
        } else {
            return false;
        }
    }
    true
}

/// Vite's getImportedChunks: a chunk's static imports, transitively, in
/// post-order (each chunk after what it imports), each once.
fn imported_chunks(
    file: &str,
    imports_map: &std::collections::HashMap<String, Vec<String>>,
) -> Vec<String> {
    fn walk(
        file: &str,
        imports_map: &std::collections::HashMap<String, Vec<String>>,
        seen: &mut std::collections::HashSet<String>,
        out: &mut Vec<String>,
    ) {
        for dep in imports_map.get(file).into_iter().flatten() {
            if seen.insert(dep.clone()) {
                walk(dep, imports_map, seen, out);
                out.push(dep.clone());
            }
        }
    }
    let mut out = Vec::new();
    walk(file, imports_map, &mut Default::default(), &mut out);
    out
}

/// Rewrite the `href` of every `<link>` whose value is `from`, keeping the tag's
/// own quoting (single, double or none), so a bundled stylesheet link is updated
/// however the page spelled it.
fn rewrite_link_hrefs(html: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(html.len() + to.len());
    let mut last = 0;
    for (start, _) in html.match_indices("<link") {
        if start < last {
            continue;
        }
        let Some(end) = html[start..].find('>') else {
            continue;
        };
        let tag = &html[start..start + end];
        let Some(value) = html_attr(tag, "href") else {
            continue;
        };
        if value != from {
            continue;
        }
        let offset = value.as_ptr() as usize - tag.as_ptr() as usize;
        out.push_str(&html[last..start + offset]);
        out.push_str(to);
        last = start + offset + value.len();
    }
    out.push_str(&html[last..]);
    out
}

/// Vite's `DEFAULT_HTML_ASSET_SOURCES` (assetSource.ts): per element, the
/// attributes holding one asset URL and the ones holding a srcset.
fn html_asset_attrs(tag_name: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    Some(match tag_name {
        "audio" | "embed" | "input" | "track" => (&["src"], &[]),
        "img" => (&["src"], &["srcset"]),
        "image" | "use" => (&["href", "xlink:href"], &[]),
        "link" => (&["href"], &["imagesrcset"]),
        "object" => (&["data"], &[]),
        "source" => (&["src"], &["srcset"]),
        "video" => (&["src", "poster"], &[]),
        "meta" => (&["content"], &[]),
        _ => return None,
    })
}

/// Vite only treats `<meta content>` as an asset for these `name`/`property`
/// values (msapplication tiles, twitter:image, Open Graph media).
fn meta_content_is_asset(tag: &str) -> bool {
    const NAMES: [&str; 7] = [
        "msapplication-tileimage",
        "msapplication-square70x70logo",
        "msapplication-square150x150logo",
        "msapplication-wide310x150logo",
        "msapplication-square310x310logo",
        "msapplication-config",
        "twitter:image",
    ];
    const PROPERTIES: [&str; 7] = [
        "og:image",
        "og:image:url",
        "og:image:secure_url",
        "og:audio",
        "og:audio:secure_url",
        "og:video",
        "og:video:secure_url",
    ];
    let matches = |attr: &str, allowed: &[&str]| {
        html_attr(tag, attr)
            .map(|v| v.trim().to_ascii_lowercase())
            .is_some_and(|v| allowed.contains(&v.as_str()))
    };
    matches("name", &NAMES) || matches("property", &PROPERTIES)
}

/// A bare (valueless) attribute such as `vite-ignore`.
fn has_bare_attr(tag: &str, name: &str) -> bool {
    tag.split_ascii_whitespace().skip(1).any(|tok| {
        tok.eq_ignore_ascii_case(name)
            || tok
                .get(..name.len() + 1)
                .is_some_and(|p| p.eq_ignore_ascii_case(&format!("{name}=")))
    })
}

/// The `<link rel>` values Vite never inlines as a data URL (html.ts
/// `noInlineLinkRels`): a favicon or manifest must stay a real file.
fn link_rel_forbids_inline(tag: &str) -> bool {
    html_attr(tag, "rel").is_some_and(|rel| {
        rel.split_ascii_whitespace().any(|r| {
            matches!(
                r.to_ascii_lowercase().as_str(),
                "icon"
                    | "apple-touch-icon"
                    | "apple-touch-startup-image"
                    | "manifest"
                    | "modulepreload"
                    | "preload"
                    | "prefetch"
            )
        })
    })
}

/// Vite's `isCSSRequest`.
fn is_css_request(url: &str) -> bool {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let ext = clean.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    matches!(
        ext,
        "css" | "less" | "sass" | "scss" | "styl" | "stylus" | "pcss" | "postcss" | "sss"
    )
}

/// Rewrite the value of each srcset candidate (`url descriptor, ...`) with `f`;
/// unchanged when no candidate changes.
fn rewrite_srcset(value: &str, mut f: impl FnMut(&str) -> Option<String>) -> Option<String> {
    let mut changed = false;
    let candidates: Vec<String> = value
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| {
            let (url, descriptor) = match c.split_once(char::is_whitespace) {
                Some((u, d)) => (u, d.trim()),
                None => (c, ""),
            };
            let url = match f(url) {
                Some(u) => {
                    changed = true;
                    u
                }
                None => url.to_string(),
            };
            if descriptor.is_empty() {
                url
            } else {
                format!("{url} {descriptor}")
            }
        })
        .collect();
    changed.then(|| candidates.join(", "))
}

/// Vite's build-html asset pass (html.ts, `getNodeAssetAttributes`): every
/// element whose attributes reference an asset (img src/srcset, link href/
/// imagesrcset, video src/poster, source, audio, track, object data, use/image
/// href, allowed meta content) gets those values rewritten by `rewrite(tag,
/// tag_name, attr, value)`, keeping the page's own quoting. A `vite-ignore`
/// attribute skips the element and is removed.
fn rewrite_html_asset_attrs(
    html: &str,
    mut rewrite: impl FnMut(&str, &str, &str, &str, bool) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    let bytes = html.as_bytes();
    for (start, _) in html.match_indices('<') {
        if start < last {
            continue;
        }
        let name_end = html[start + 1..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '-'))
            .map(|i| start + 1 + i)
            .unwrap_or(html.len());
        if name_end == start + 1
            || name_end >= bytes.len()
            || !matches!(bytes[name_end], b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>')
        {
            continue;
        }
        let tag_name = html[start + 1..name_end].to_ascii_lowercase();
        let Some((src_attrs, srcset_attrs)) = html_asset_attrs(&tag_name) else {
            continue;
        };
        let Some(end) = html[start..].find('>') else {
            continue;
        };
        let tag = &html[start..start + end];
        // (offset within tag, length, replacement)
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        if let Some((pos, len)) = vite_ignore_attr_span(tag) {
            // Vite removes the attribute alone (its source location), the
            // whitespace around it standing.
            edits.push((pos, len, String::new()));
        } else if tag_name != "meta" || meta_content_is_asset(tag) {
            for (attrs, srcset) in [(src_attrs, false), (srcset_attrs, true)] {
                for attr in attrs.iter() {
                    let Some(value) = html_attr(tag, attr) else {
                        continue;
                    };
                    if let Some(new) = rewrite(tag, &tag_name, attr, value, srcset) {
                        let offset = value.as_ptr() as usize - tag.as_ptr() as usize;
                        edits.push((offset, value.len(), new));
                    }
                }
            }
        }
        if edits.is_empty() {
            continue;
        }
        edits.sort_by_key(|e| e.0);
        out.push_str(&html[last..start]);
        let mut cursor = 0;
        for (offset, len, new) in edits {
            out.push_str(&tag[cursor..offset]);
            out.push_str(&new);
            cursor = offset + len;
        }
        out.push_str(&tag[cursor..]);
        last = start + end;
    }
    out.push_str(&html[last..]);
    out
}

/// The byte span of a bare `vite-ignore` attribute inside `tag` (the text
/// between `<` and `>`), as Vite's `removeViteIgnoreAttr` cuts it: the
/// attribute alone, the whitespace around it standing.
fn vite_ignore_attr_span(tag: &str) -> Option<(usize, usize)> {
    if !has_bare_attr(tag, "vite-ignore") {
        return None;
    }
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find("vite-ignore") {
        let pos = from + found;
        let end = pos + "vite-ignore".len();
        let at_boundary = tag[..pos]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
            && tag[end..]
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || c == '/' || c == '=');
        if at_boundary {
            let len = match tag[end..].strip_prefix('=') {
                // `vite-ignore=""`: the value goes with it.
                Some(value) => {
                    let value_len = match value.chars().next() {
                        Some(q @ ('"' | '\'')) => value[1..].find(q).map_or(value.len(), |i| i + 2),
                        _ => value
                            .find(|c: char| c.is_whitespace() || c == '/')
                            .unwrap_or(value.len()),
                    };
                    end - pos + 1 + value_len
                }
                None => end - pos,
            };
            return Some((pos, len));
        }
        from = end;
    }
    None
}

/// `html` with the `vite-ignore` attribute cut off every `<script>` that
/// carries it (Vite's build-html: the element stays, the marker goes).
fn strip_script_vite_ignore(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    for (start, tag, name) in html_tags::tags(html) {
        if start < last || !name.eq_ignore_ascii_case("script") {
            continue;
        }
        let Some((pos, len)) = vite_ignore_attr_span(tag) else {
            continue;
        };
        out.push_str(&html[last..start + pos]);
        last = start + pos + len;
    }
    out.push_str(&html[last..]);
    out
}

/// Vite's `postImportMapHook`: an `<script type="importmap">` that follows
/// the first module script or modulepreload link moves before it (an import
/// map must come first to apply), on its own line.
fn move_import_map(html: &str) -> String {
    static IMPORT_MAP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?is)[ 	]*<script[^>]*type\s*=\s*(?:"importmap"|'importmap'|importmap)[^>]*>.*?</script>"#,
        )
        .unwrap()
    });
    static IMPORT_MAP_APPEND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)[ 	]*<(?:script[^>]*type\s*=\s*(?:"module"|'module'|module)|link[^>]*rel\s*=\s*(?:"modulepreload"|'modulepreload'|modulepreload))[^>]*>"#,
        )
        .unwrap()
    });
    if !IMPORT_MAP_APPEND.is_match(html) {
        return html.to_string();
    }
    let Some(map) = IMPORT_MAP.find(html) else {
        return html.to_string();
    };
    let import_map = map.as_str().to_string();
    let without = format!("{}{}", &html[..map.start()], &html[map.end()..]);
    let Some(first) = IMPORT_MAP_APPEND.find(&without) else {
        return without;
    };
    format!(
        "{}{import_map}
{}",
        &without[..first.start()],
        &without[first.start()..]
    )
}

/// `html` with each `<script src>` naming a public file rewritten by
/// `to_public` (Vite's build-html prefixes the base), its quoting kept.
fn rewrite_script_srcs(html: &str, mut to_public: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    for (start, tag, name) in html_tags::tags(html) {
        if start < last || !name.eq_ignore_ascii_case("script") {
            continue;
        }
        if vite_ignore_attr_span(tag).is_some() {
            continue;
        }
        let Some(value) = html_attr(tag, "src") else {
            continue;
        };
        let Some(new) = to_public(value) else {
            continue;
        };
        let offset = value.as_ptr() as usize - tag.as_ptr() as usize;
        out.push_str(&html[last..start + offset]);
        out.push_str(&new);
        last = start + offset + value.len();
    }
    out.push_str(&html[last..]);
    out
}

/// The `url` of each `import("url")` / `import('url')` in a classic inline
/// `<script>` (Vite's `extractImportExpressionFromClassicScript`, on the code
/// with its literals and comments blanked): the byte span of the url inside
/// `code` (quotes excluded) and the url.
fn classic_script_imports(code: &str) -> Vec<(usize, usize, String)> {
    let clean = blank_js_literals(code);
    let bytes = clean.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = clean[from..].find("import") {
        let at = from + found;
        from = at + "import".len();
        // `\bimport`, not `.import` (a member), unless after `..`.
        let before = &clean[..at];
        if before
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            continue;
        }
        if before.ends_with('.') && !before.ends_with("..") {
            continue;
        }
        let mut i = from;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'(') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(&quote) = bytes.get(i).filter(|q| **q == b'"' || **q == b'\'') else {
            continue;
        };
        let url_start = i + 1;
        let Some(close) = clean[url_start..].find(quote as char) else {
            continue;
        };
        let url_end = url_start + close;
        let mut j = url_end + 1;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if bytes.get(j) != Some(&b')') {
            continue;
        }
        out.push((url_start, url_end, code[url_start..url_end].to_string()));
        from = j + 1;
    }
    out
}

/// `code` with the contents of its strings, templates and comments blanked
/// to spaces (strip-literal), the same length, so offsets carry over.
fn blank_js_literals(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.char_indices().peekable();
    let blank = |out: &mut String, c: char| {
        out.extend(std::iter::repeat_n(' ', c.len_utf8()));
    };
    while let Some((_, c)) = chars.next() {
        match c {
            '"' | '\'' | '`' => {
                out.push(c);
                let mut escaped = false;
                for (_, d) in chars.by_ref() {
                    if escaped {
                        blank(&mut out, d);
                        escaped = false;
                    } else if d == '\\' {
                        blank(&mut out, d);
                        escaped = true;
                    } else if d == c {
                        out.push(d);
                        break;
                    } else if d == '\n' {
                        out.push(d);
                    } else {
                        blank(&mut out, d);
                    }
                }
            }
            '/' if chars.peek().is_some_and(|(_, n)| *n == '/') => {
                out.push(' ');
                for (_, d) in chars.by_ref() {
                    if d == '\n' {
                        out.push(d);
                        break;
                    }
                    blank(&mut out, d);
                }
            }
            '/' if chars.peek().is_some_and(|(_, n)| *n == '*') => {
                out.push(' ');
                let mut star = false;
                for (_, d) in chars.by_ref() {
                    if star && d == '/' {
                        out.push(' ');
                        break;
                    }
                    star = d == '*';
                    if d == '\n' {
                        out.push(d);
                    } else {
                        blank(&mut out, d);
                    }
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// Every `<script>` body without `src` and not a module, with each
/// `import("url")` url rewritten by `rewrite` (None keeps it).
fn rewrite_classic_script_imports(
    html: &str,
    mut rewrite: impl FnMut(&str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    for (start, tag, name) in html_tags::tags(html) {
        if start < last || !name.eq_ignore_ascii_case("script") {
            continue;
        }
        // A `type="MODULE"` script is a classic one, as html.ts reads it.
        if html_attr(tag, "src").is_some()
            || html_attr(tag, "type") == Some("module")
            || tag.ends_with('/')
        {
            continue;
        }
        let body_start = start + tag.len() + 1;
        let Some(close) = html[body_start..].find("</script") else {
            continue;
        };
        let body = &html[body_start..body_start + close];
        let mut body_out = String::with_capacity(body.len());
        let mut body_last = 0;
        for (s, e, url) in classic_script_imports(body) {
            if let Some(new) = rewrite(&url) {
                body_out.push_str(&body[body_last..s]);
                body_out.push_str(&new);
                body_last = e;
            }
        }
        if body_last == 0 {
            continue;
        }
        body_out.push_str(&body[body_last..]);
        out.push_str(&html[last..body_start]);
        out.push_str(&body_out);
        last = body_start + close;
    }
    out.push_str(&html[last..]);
    out
}

/// Vite's `isExcludedUrl` for html asset references: fragments, data URLs and
/// external (`scheme://`, `//`) URLs are left alone.
fn is_excluded_html_url(url: &str) -> bool {
    url.is_empty()
        || url.starts_with('#')
        || url.starts_with("data:")
        || url.starts_with("//")
        || url.split_once("://").is_some_and(|(scheme, _)| {
            !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphabetic())
        })
}

/// The assets a page references, in document order: each one's source
/// relative to the root (vite:asset's `originalFileName`, the manifest key)
/// and its emitted file (the page's `assets`).
type HtmlAssets = Vec<(String, String)>;

/// Emit one html-referenced source asset (hashed under `assetFileNames`, or
/// inlined as a data URL when small and inlining is allowed) and return its URL
/// from the page, `encodeURIPath`'d as Vite writes it. `seen` dedupes by
/// resolved path across the page's references; an emitted file is recorded
/// in `html_assets`.
#[allow(clippy::too_many_arguments)]
fn emit_html_asset(
    abs: &Path,
    suffix: &str,
    root: &Path,
    out_dir: &Path,
    page: PageUrls<'_>,
    opts: CssAssetOpts<'_>,
    no_inline: bool,
    emitted: &mut Vec<(String, usize)>,
    seen: &mut std::collections::HashMap<PathBuf, String>,
    html_assets: &mut HtmlAssets,
) -> Option<String> {
    let abs = abs.canonicalize().ok()?;
    let source = abs
        .strip_prefix(root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| abs.to_string_lossy().replace('\\', "/"));
    // `seen` maps a source to its emitted file.
    if let Some(file) = seen.get(&abs) {
        html_assets.push((source, file.clone()));
        let url = encode_uri_path(&page.asset(file));
        return Some(format!("{url}{suffix}"));
    }
    let data = std::fs::read(&abs).ok()?;
    let ext = abs.extension().and_then(|s| s.to_str()).unwrap_or("");
    // Vite's shouldInline: never an .html, never a link icon/manifest, never an
    // svg addressed by fragment; otherwise anything under assetsInlineLimit.
    if !(no_inline
        || ext.eq_ignore_ascii_case("html")
        || (data.len() as u64) >= opts.inline_limit
        || (ext.eq_ignore_ascii_case("svg") && suffix.contains('#')))
    {
        if ext.eq_ignore_ascii_case("svg") {
            return Some(svg_data_url(&String::from_utf8_lossy(&data)));
        }
        return Some(format!("data:{};base64,{}", asset_mime(ext), b64(&data)));
    }
    let hash = content_hash(&data);
    let stem = abs.file_stem().and_then(|s| s.to_str()).unwrap_or("asset");
    let name = match opts.known_assets.and_then(|known| known.get(&hash)) {
        // The bytes are an asset rolldown emitted: that file, by its name.
        Some(file) => file.clone(),
        None => {
            let name = render_asset_name(opts.asset_names, &sanitize_asset_name(stem), &hash, ext);
            let dest = out_dir.join(&name);
            if let Some(p) = dest.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            std::fs::write(&dest, &data).ok()?;
            emitted.push((name.clone(), data.len()));
            name
        }
    };
    html_assets.push((source, name.clone()));
    let url = encode_uri_path(&page.asset(&name));
    seen.insert(abs, name);
    Some(format!("{url}{suffix}"))
}

/// The new value for one html asset reference (html.ts asset attribute branch):
/// the url is percent-decoded first (`decodeURIIfPossible`; one that does not
/// decode is left alone); a `publicDir` file keeps its path under the base; a
/// bundle-relative source file is emitted hashed (or inlined); a stylesheet
/// `<link>` is left to the stylesheet pass; a value naming an input of the
/// object `input` (`named_output`, with or without its leading slash) and
/// anything else (external, data:, missing) stays as written. A `src` value
/// is `partialEncodeURIPath`'d, a srcset candidate `encodeURIPath`'d, as
/// Vite writes them.
#[allow(clippy::too_many_arguments)]
fn html_asset_url(
    tag: &str,
    tag_name: &str,
    value: &str,
    srcset: bool,
    html_dir: &Path,
    root: &Path,
    public_dir: Option<&Path>,
    named_output: &[String],
    out_dir: &Path,
    page: PageUrls<'_>,
    opts: CssAssetOpts<'_>,
    emitted: &mut Vec<(String, usize)>,
    seen: &mut std::collections::HashMap<PathBuf, String>,
    html_assets: &mut HtmlAssets,
) -> Option<String> {
    let decoded = decode_uri(value)?;
    let value = decoded.as_str();
    if is_excluded_html_url(value) {
        return None;
    }
    let cut = value.find(['?', '#']).unwrap_or(value.len());
    let (clean, query) = value.split_at(cut);
    if let (Some(rest), Some(public_dir)) = (clean.strip_prefix('/'), public_dir) {
        if public_dir.join(rest).is_file() {
            let url = format!("{}{query}", page.public(clean));
            // html.ts: a srcset candidate the base left as it was keeps its
            // own text (`result !== decodedUrl ? encodeURIPath(result) : url`),
            // so `/pub%20name.png 1x` is not re-encoded under `base: "/"`; a
            // `src` is always written anew, partially encoded, so the same
            // value comes out decoded (`/pub name.png`).
            if srcset && url == value {
                return None;
            }
            return Some(if srcset {
                encode_uri_path(&url)
            } else {
                partial_encode_uri_path(&url)
            });
        }
    }
    if tag_name == "link"
        && is_css_request(clean)
        && html_attr(tag, "media").is_none()
        && html_attr(tag, "disabled").is_none()
        && !has_bare_attr(tag, "disabled")
    {
        return None;
    }
    if named_output
        .iter()
        .any(|name| name == value || Some(name.as_str()) == value.strip_prefix('/'))
    {
        return None;
    }
    let abs = resolve_html_ref(clean, html_dir, root);
    if !abs.is_file() {
        return None;
    }
    let no_inline = tag_name == "link" && link_rel_forbids_inline(tag);
    // An emitted asset's URL keeps the whole postfix (`?v=2#frag`), as
    // html.ts appends `getAssetUrlPostfix` to it; an inlined one has none.
    emit_html_asset(
        &abs,
        query,
        root,
        out_dir,
        page,
        opts,
        no_inline,
        emitted,
        seen,
        html_assets,
    )
}

use oj_compiler::html::html_attr;

/// Vite's html-proxy inline CSS (html.ts, css.ts): every `<style>` body and
/// every `style=""` attribute holding a `url(` or `image-set(` goes through
/// the CSS pipeline as a `?html-proxy&inline-css` module: its `@import`s
/// inlined against the page's directory, PostCSS, its urls rewritten under
/// the page's base; a `<style>` minified under `build.cssMinify` with
/// `</style` escaped, an attribute's `"` as `&quot;`.
#[allow(clippy::too_many_arguments)]
async fn transform_inline_styles(
    html: &str,
    html_dir: &Path,
    root: &Path,
    host: &Option<Arc<oj_server::plugins::PluginHost>>,
    has_postcss: bool,
    css_cfg: &Option<oj_config::CssConfig>,
    resolve: &oj_css::CssResolveConfig,
    out_dir: &Path,
    page: PageUrls<'_>,
    opts: CssAssetOpts<'_>,
    emitted: &mut Vec<(String, usize)>,
    seen: &mut std::collections::HashMap<PathBuf, String>,
    html_assets: &mut HtmlAssets,
) -> anyhow::Result<String> {
    let lower = html.to_ascii_lowercase();
    if !lower.contains("<style") && !lower.contains("style=") {
        return Ok(html.to_string());
    }
    let _ = host;
    // The page's attribute assets map a source to its emitted file too, so
    // one file referenced both ways is written once.
    let page_opts = CssAssetOpts {
        url_base: Some(page.page_base),
        urls: Some(page.urls),
        host: Some(page.host()),
        ..opts
    };
    let page_base = page.page_base;
    // The proxy module's imports and urls resolve against the page's
    // directory, as Vite's `index.html?html-proxy&inline-css` id does.
    let proxy = html_dir.join("__html_inline_css__.css");
    let lowered = css_cfg
        .as_ref()
        .and_then(|c| c.transformer.as_deref())
        .is_some_and(|t| t == "lightningcss");
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    let bytes = html.as_bytes();
    for (start, _) in html.match_indices('<') {
        if start < last {
            continue;
        }
        let name_end = html[start + 1..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '-'))
            .map(|i| start + 1 + i)
            .unwrap_or(html.len());
        if name_end == start + 1
            || name_end >= bytes.len()
            || !matches!(bytes[name_end], b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>')
        {
            continue;
        }
        let tag_name = html[start + 1..name_end].to_ascii_lowercase();
        let Some(end) = html[start..].find('>') else {
            continue;
        };
        let tag = &html[start..start + end];
        if tag_name == "style" && !tag.ends_with('/') {
            let body_start = start + end + 1;
            let Some(close) = lower[body_start..].find("</style") else {
                continue;
            };
            let body = &html[body_start..body_start + close];
            // A body of whitespace alone is still processed: Vite's
            // minifyCSS turns it into `<style></style>`; unminified it
            // stays as written.
            if body.trim().is_empty() && !resolve.as_ref().minify {
                continue;
            }
            let mut css = if body.trim().is_empty() {
                String::new()
            } else {
                compile_inline_css(body, &proxy, root, has_postcss, resolve, lowered).await?
            };
            css = rebase_inline_css_urls(
                &css,
                html_dir,
                out_dir,
                page_base,
                page_opts,
                emitted,
                seen,
                html_assets,
                root,
            );
            let r = resolve.as_ref();
            if r.minify {
                css = oj_css::minify_css("style.css", &css, r.targets, r.lightning)
                    .map_err(|e| anyhow::anyhow!(e))?
                    .trim_end()
                    .to_string();
            }
            let css = escape_style_close(&css);
            out.push_str(&html[last..body_start]);
            out.push_str(&css);
            last = body_start + close;
            continue;
        }
        let Some(value) = html_attr(tag, "style") else {
            continue;
        };
        if !value.contains("url(") && !value.contains("image-set(") {
            continue;
        }
        // A style attribute is a declaration list, kept as written but for
        // its urls (Vite wraps it in a rule for PostCSS and unwraps it; its
        // text is not minified).
        let css = rebase_inline_css_urls(
            value,
            html_dir,
            out_dir,
            page_base,
            page_opts,
            emitted,
            seen,
            html_assets,
            root,
        );
        let css = css.replace('"', "&quot;");
        let offset = value.as_ptr() as usize - tag.as_ptr() as usize;
        out.push_str(&html[last..start + offset]);
        out.push_str(&css);
        last = start + offset + value.len();
    }
    out.push_str(&html[last..]);
    Ok(out)
}

/// [`rebase_css_urls`] for a page's inline CSS: the files its urls emit join
/// the page's assets (build-html adds them to the chunk's importedAssets).
#[allow(clippy::too_many_arguments)]
fn rebase_inline_css_urls(
    css: &str,
    html_dir: &Path,
    out_dir: &Path,
    page_base: &str,
    opts: CssAssetOpts<'_>,
    emitted: &mut Vec<(String, usize)>,
    seen: &mut std::collections::HashMap<PathBuf, String>,
    html_assets: &mut HtmlAssets,
    root: &Path,
) -> String {
    let before: std::collections::HashSet<PathBuf> = seen.keys().cloned().collect();
    let out = rebase_css_urls(css, html_dir, out_dir, page_base, opts, emitted, seen).into_owned();
    let mut added: Vec<(&PathBuf, &String)> =
        seen.iter().filter(|(k, _)| !before.contains(*k)).collect();
    added.sort_by_key(|(_, file)| emitted.iter().position(|(e, _)| e == *file));
    for (source, file) in added {
        let source = source
            .strip_prefix(root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| source.to_string_lossy().replace('\\', "/"));
        html_assets.push((source, file.clone()));
    }
    out
}

/// One inline sheet through the CSS pipeline: `@import`s inlined, PostCSS /
/// Tailwind when configured, lowered under `css.transformer: "lightningcss"`.
async fn compile_inline_css(
    css: &str,
    proxy: &Path,
    root: &Path,
    has_postcss: bool,
    resolve: &oj_css::CssResolveConfig,
    lowered: bool,
) -> anyhow::Result<String> {
    let mut source = oj_css::inline_imports_with(css, proxy, &resolve.as_ref())
        .map_err(|e| anyhow::anyhow!(e))?
        .into_owned();
    if has_postcss || oj_server::sidecar::is_tailwind_css(&source) {
        source = expand_css_via_engine(root, proxy, &source).await?;
    }
    let out = oj_css::compile_css_for_build(
        "/index.html?html-proxy&inline-css.css",
        source,
        &resolve.as_ref(),
        lowered,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    Ok(out.css)
}

/// css-post's `styleTagCloseRE` replacement: a `</style` inside an inline
/// sheet would close the element.
fn escape_style_close(css: &str) -> String {
    let lower = css.to_ascii_lowercase();
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    for (at, _) in lower.match_indices("</style") {
        out.push_str(&css[last..at]);
        out.push_str("<\\/style");
        last = at + "</style".len();
    }
    out.push_str(&css[last..]);
    out
}

fn scan_attrs(html: &str, tag_prefix: &str, attr_name: &str) -> Vec<String> {
    let mut values = Vec::new();
    for (start, _) in html.match_indices(tag_prefix) {
        let Some(end) = html[start..].find('>') else {
            continue;
        };
        let tag = &html[start..start + end];
        if tag_prefix == "<script" && html_attr(tag, "type") != Some("module") {
            continue;
        }
        if let Some(value) = html_attr(tag, attr_name) {
            values.push(value.to_string());
        }
    }
    values
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_ssr(
    root: &Path,
    out_dir: &Path,
    entries: &[(String, String)],
    mode: &str,
    config: &oj_config::OjConfig,
    app_env: &oj_env::AppEnv,
    sourcemap: oj_config::Sourcemap,
    cli: &CliOptions,
    rolldown: &tokio::runtime::Handle,
) -> anyhow::Result<String> {
    use rolldown::{IsExternal, Platform};

    // Every entry `build.ssr` names (build.ts: `options.ssr` as a path, else
    // the whole `rolldownOptions.input`), each the chunk `[name]` its key or
    // stem gives it; the server templates import the first.
    let ssr_inputs: Vec<InputItem> = entries
        .iter()
        .map(|(name, entry)| InputItem {
            name: Some(name.clone()),
            import: if entry.starts_with('.') || Path::new(entry).is_absolute() {
                entry.clone()
            } else {
                format!("./{entry}")
            },
        })
        .collect();
    let Some((stem, _)) = entries.first().cloned() else {
        bail!("build.ssr resolved to no entries");
    };

    fs::create_dir_all(out_dir)?;
    let started = Instant::now();
    let collected_css: CollectedCss = Arc::new(Mutex::new(Vec::new()));

    let node_env = app_env.node_env().to_string();
    let is_production = app_env.is_production();
    let ssr_base = vite_ssr_base_url(config.base.as_deref().unwrap_or("/"));
    let plugin_host = user_plugin_host(
        PluginsFrom::Probe(cli.config.as_deref()),
        root,
        &ssr_base,
        &serde_json::json!(config.define),
        &serde_json::json!(config.environments),
        "ssr",
        mode,
    )
    .await?;
    install_build_resolvers(&plugin_host, root, config, "ssr");
    let plugin_defines = plugin_config_defines(&plugin_host).await;
    let env_delta = plugin_env_delta(&plugin_host).await;

    // Vite's SSR externalization: dependencies stay external unless
    // `ssr.noExternal` (or a webworker target) bundles them; `ssr.external` wins.
    // Like Vite, a dependency is only external if its resolved file can be
    // handed to Node (isExternalizable resolves, then canExternalizeFile, which
    // allows only JavaScript): a stylesheet, JSON or raw TypeScript/JSX
    // dependency file bundles no matter the config, since plain Node cannot
    // load it.
    let externals = Arc::new(oj_config::ssr_externals(config));
    let dep_resolver = Arc::new(oj_server::ssr_resolver(root, config));
    let external = IsExternal::Fn(Some(Arc::new({
        let externals = Arc::clone(&externals);
        let dep_resolver = Arc::clone(&dep_resolver);
        let resolve_root = root.to_path_buf();
        let node_modules = root.join("node_modules");
        move |spec: &str, _importer, is_resolved: bool| {
            let ext = if is_resolved {
                // Fallback for dependencies reached some other way (a plugin
                // resolution, a nested node_modules); kept as their resolved path.
                spec.contains("node_modules")
                    && crate::start_host::can_externalize_file(spec)
                    && oj_config::SsrExternals::package_of_path(spec)
                        .is_none_or(|pkg| externals.is_external_pkg(pkg))
            } else {
                // Externalize a dependency by its bare specifier, as Vite does, so the
                // server bundle imports `react`, not an absolute path. Only a name that
                // is an installed package qualifies; an alias or a plugin virtual that
                // merely looks bare resolves and bundles as usual. Vite resolves from
                // root in builds (no importer); a specifier oj's resolver cannot place
                // keeps today's by-name externalization rather than failing the build.
                let bare = !spec.starts_with('.')
                    && !spec.starts_with('/')
                    && !spec.starts_with('\0')
                    && !spec.contains(':');
                // An id listed VERBATIM in `ssr.external` is forced external, as
                // in Vite; package-name entries and the default still resolve.
                bare && (externals.external.iter().any(|e| e == spec) || {
                    let pkg = oj_config::SsrExternals::package_of(spec);
                    externals.is_external_pkg(pkg)
                        && node_modules.join(pkg).join("package.json").is_file()
                        && dep_resolver
                            .resolve(&resolve_root, spec)
                            .map(|p| crate::start_host::can_externalize_file(&p.to_string_lossy()))
                            .unwrap_or(true)
                })
            };
            Box::pin(async move { Ok(ext) })
        }
    })));

    let emit = Arc::new(EmitState::new(root.to_path_buf()));
    let mut oj_plugins: Vec<SharedPluginable> = resolve_plugins(root, config);
    let stylex =
        oj_server::stylex::plugin_for(root, config, "build").map_err(|e| anyhow::anyhow!(e))?;
    if let Some(plugin) = &stylex {
        oj_plugins.push(crate::stylex_plugin::transform_for_build(plugin));
    }
    if let Some(host) = &plugin_host {
        oj_plugins.push(Pluginable::new_shared(OjUserPlugin::new(
            Arc::clone(host),
            Arc::clone(&emit),
            host.build_hook_plan().await,
            bundle_graph::jsx_config(config),
        )));
    }
    oj_plugins.extend(tsconfig_paths_plugin(root, config, "ssr", false));
    oj_plugins.extend(dedupe_plugin(
        root,
        oj_config::environment_dedupe(config, "ssr"),
    ));
    // Vite's server environment writes its assets (the chunks' stylesheets
    // through css-post's renderChunk, an imported image or `?url` sheet
    // through vite:asset) only under its `build.emitAssets`
    // (`build.ssrEmitAssets`, else `environments.ssr.build.emitAssets`,
    // else `build.emitAssets`, else off); otherwise vite:asset drops every
    // asset but the source maps from the bundle before it is written.
    let emit_assets = oj_config::ssr_emit_assets(config);
    let ro_opts = oj_config::rolldown_options(config);
    let out_ov = ro_output_overrides(ro_opts);
    let assets_dir = oj_config::build_assets_dir(config);
    let asset_names_pattern = ro_output_str(ro_opts, "assetFileNames")
        .unwrap_or_else(|| oj_config::assets_dir_path(&assets_dir, "[name]-[hash][extname]"));
    let css_split = css_code_split_of(config, "ssr");
    let sheet_registry: SharedSheetRegistry = Arc::default();
    let file_url_assets: FileUrlAssets = Arc::default();
    let base = decoded_base(config.base.as_deref().unwrap_or("/"))?;
    // How the server's output URLs are written: `ssr: true` to the config's
    // `experimental.renderBuiltUrl`, never relative.
    let built_urls = BuiltUrls::new(
        &base,
        plugin_host.as_ref(),
        oj_config::render_built_url_fn(config),
        true,
    );
    oj_plugins.push(Pluginable::new_shared(OjCssPlugin {
        collected: Arc::clone(&collected_css),
        root: root.to_path_buf(),
        routes_id: routes_module_id(root),
        has_postcss: oj_server::has_postcss_config(root),
        inline_limit: assets_inline_limit_of(config),
        client: false,
        resolve: css_resolve_of(root, config, "ssr", is_production),
        base: base.clone(),
        urls: Arc::clone(&built_urls),
        host: plugin_host.clone(),
        css_transform_enabled: Arc::new(tokio::sync::OnceCell::new()),
        css: Arc::new(css_only_config(config.css.clone())),
        json: oj_config::json_options(config),
        glob_paths: glob_paths_resolver(root, config, "ssr"),
        html_inline: Arc::new(Mutex::new(std::collections::HashMap::new())),
        worker: None,
        worker_bundles: Default::default(),
        worker_chain: Default::default(),
        pages: Default::default(),
        chunk_css_hashing: (emit_assets && css_split)
            .then(|| (out_dir.to_path_buf(), asset_names_pattern.clone())),
        url_sheets: emit_assets.then(|| (out_dir.to_path_buf(), asset_names_pattern.clone())),
        sheet_registry: emit_assets.then(|| Arc::clone(&sheet_registry)),
        url_postfixes: Default::default(),
        file_url_assets: Arc::clone(&file_url_assets),
        emit: Some(Arc::clone(&emit)),
        sheets_record: None,
        rendered: Default::default(),
    }));
    oj_plugins.push(Pluginable::new_shared(ViteLoadFallback));
    let ssr_entry_pattern = ro_output_str(ro_opts, "entryFileNames");
    let sourcemap_ov = ro_sourcemap_options(ro_opts);
    // Vite's SSR output names: `[name].<ext>` by the output format and the
    // package's `type` (build.ts resolveOutputJsExtension: a commonjs
    // package's es output is `.mjs`, anything else `.js`; a module package's
    // cjs or umd output is `.cjs`, anything else `.js`; `js` throughout for a
    // webworker target) and chunks under `assetsDir` (build.ts:
    // `entryFileNames`, `chunkFileNames`).
    let pkg_type_module = oj_config::nearest_package_type(root).as_deref() == Some("module");
    let js_ext = match (externals.webworker(), pkg_type_module, out_ov.format) {
        (true, _, _) => "js",
        (false, true, Some(OutputFormat::Cjs | OutputFormat::Umd)) => "cjs",
        (false, true, _) => "js",
        (false, false, None | Some(OutputFormat::Esm)) => "mjs",
        (false, false, Some(_)) => "js",
    };
    // The entry's file: Vite's `[name].{js_ext}` unless `output.entryFileNames`
    // names it (a pattern of `[name]`/`[format]` is spelled out here; one
    // with a hash is read back from the bundle's output below).
    let ssr_entry_file = match &ssr_entry_pattern {
        Some(pattern) => pattern.replace("[name]", &stem).replace(
            "[format]",
            match out_ov.format {
                Some(OutputFormat::Cjs) => "cjs",
                Some(OutputFormat::Iife) => "iife",
                Some(OutputFormat::Umd) => "umd",
                _ => "es",
            },
        ),
        None => format!("{stem}.{js_ext}"),
    };
    // Vite's server default is `minify: false`, but a `build.minify` the
    // config sets applies to the server environment as to the client
    // (resolveBuildEnvironmentOptions: the default is only a default).
    // The environment's own value first (a boolean or a minifier's name),
    // else the top level's; `"esbuild"` hands rolldown `minify: false` and
    // lets the host's vite:esbuild-transpile minify each chunk, as on the
    // client (build.ts resolvedMinify), so the output is not minified twice.
    let ssr_minify_setting: Option<oj_config::BoolOrString> =
        oj_config::environment_build_bool(config, "ssr", "minify")
            .map(oj_config::BoolOrString::Bool)
            .or_else(|| {
                config
                    .environments
                    .as_ref()
                    .and_then(|e| e.get("ssr"))
                    .and_then(|e| e.get("build"))
                    .and_then(|b| b.get("minify"))
                    .and_then(|v| v.as_str())
                    .map(|s| oj_config::BoolOrString::Str(s.to_string()))
            })
            .or_else(|| config.build.as_ref().and_then(|b| b.minify.clone()));
    let ssr_minify = ssr_minify_setting.as_ref().is_some_and(|m| match m {
        oj_config::BoolOrString::Bool(b) => *b,
        oj_config::BoolOrString::Str(s) => s != "false",
    });
    let ssr_esbuild =
        matches!(&ssr_minify_setting, Some(oj_config::BoolOrString::Str(s)) if s == "esbuild");
    // Vite's buildOutputOptions apply to every environment: the config's
    // `rollupOptions.output` overrides (format, file names, banners,
    // exports, minify) reach the SSR bundle as they reach the client's.
    let mut bundler = BundlerBuilder::default()
        .with_plugins(oj_plugins)
        .with_options(BundlerOptions {
            input: Some(ssr_inputs),
            cwd: Some(root.to_path_buf()),
            dir: Some(out_dir.display().to_string()),
            resolve: rolldown_resolve_for(root, config, "ssr", is_production),
            tsconfig: build_tsconfig(config),
            transform: transform_options(config, is_production, "ssr"),
            platform: Some(if externals.webworker() {
                Platform::Browser
            } else {
                Platform::Node
            }),
            external: Some(external),
            format: Some(out_ov.format.unwrap_or(OutputFormat::Esm)),
            preserve_entry_signatures: Some(
                ro_opts
                    .and_then(|o| o.get("preserveEntrySignatures"))
                    .and_then(preserve_entry_signatures_of)
                    .unwrap_or(rolldown_common::PreserveEntrySignatures::AllowExtension),
            ),
            entry_filenames: Some(
                ssr_entry_pattern
                    .clone()
                    .unwrap_or_else(|| format!("[name].{js_ext}"))
                    .into(),
            ),
            chunk_filenames: Some(
                ro_output_str(ro_opts, "chunkFileNames")
                    .unwrap_or_else(|| {
                        oj_config::assets_dir_path(
                            &oj_config::build_assets_dir(config),
                            &format!("[name]-[hash].{js_ext}"),
                        )
                    })
                    .into(),
            ),
            asset_filenames: Some(asset_names_pattern.clone().into()),
            // A webworker-targeted server with one entry is one file
            // (build.ts: `codeSplitting: false` then), as is a bundle whose
            // output asks for `inlineDynamicImports`.
            code_splitting: (out_ov.inline_dynamic_imports || externals.webworker())
                .then_some(rolldown_common::CodeSplittingMode::Bool(false)),
            banner: addon_option(out_ov.banner),
            footer: addon_option(out_ov.footer),
            intro: addon_option(out_ov.intro),
            outro: addon_option(out_ov.outro),
            globals: out_ov
                .globals
                .map(|g| rolldown_common::GlobalsOutputOption::FxHashMap(g.into_iter().collect())),
            paths: out_ov
                .paths
                .map(|p| rolldown_common::PathsOutputOption::FxHashMap(p.into_iter().collect())),
            name: out_ov.name,
            extend: out_ov.extend,
            exports: out_ov.exports,
            hash_characters: out_ov.hash_characters,
            external_live_bindings: out_ov.external_live_bindings,
            keep_names: out_ov.keep_names,
            // Vite's `topLevelVar: true`, on every build's output.
            top_level_var: Some(true),
            minify: Some(if ssr_esbuild {
                rolldown_common::RawMinifyOptions::Bool(false)
            } else {
                ro_output_minify(out_ov.minify.as_ref(), rolldown_minify(ssr_minify))
            }),
            comments: Some(vite_output_comments_with(
                ssr_minify,
                false,
                out_ov.comments.as_ref(),
            )),
            sourcemap: env_sourcemap(config, "ssr", sourcemap),
            sourcemap_ignore_list: sourcemap_ov.ignore_list,
            sourcemap_debug_ids: sourcemap_ov.debug_ids,
            sourcemap_base_url: sourcemap_ov.base_url,
            sourcemap_exclude_sources: sourcemap_ov.exclude_sources,
            define: Some({
                // `keepProcessEnv` defaults to true for a server consumer, so only
                // the webworker target gets Vite's `process.env` -> `{}` defines;
                // a Node server keeps `process.env.NODE_ENV` as written, Vite's
                // identity define holding rolldown's own replacement off
                // (build.ts: `'process.env.NODE_ENV': 'process.env.NODE_ENV'`).
                let mut pairs = if externals.webworker() {
                    process_env_defines(&node_env)
                } else {
                    vec![node_env_identity_define()]
                };
                pairs.push(import_meta_hot_define());
                pairs.extend(app_env.import_meta_env_defines(
                    oj_env::get(),
                    &env_delta,
                    &ssr_base,
                    true,
                ));
                // Vite's define for a bundled environment: a key the env has
                // not is `undefined` (define.ts `importMetaFallbackKeys`).
                pairs.push(("import.meta.env.*".into(), "undefined".into()));
                pairs.extend(oj_config::config_defines(config));
                pairs.extend(oj_config::environment_defines(config, "ssr"));
                pairs.extend(plugin_defines);
                oj_env::fold_env_keys_into_object(pairs)
                    .into_iter()
                    .collect()
            }),
            ..Default::default()
        })
        .build()
        .map_err(rolldown_failure!("rolldown init failed"))?;

    let mut output = match on_rolldown(rolldown, bundler.write())
        .await
        .map_err(rolldown_failure!("ssr build failed"))
    {
        Ok(output) => output,
        Err(err) => return Err(fail_with_plugin_hooks(err, &plugin_host).await),
    };
    on_rolldown(rolldown, bundler.close())
        .await
        .map_err(|errs| anyhow::anyhow!("ssr close failed:\n{errs:?}"))?;

    if let Some(host) = &plugin_host {
        if let Err(e) = host.build_end(None).await {
            bail!("plugin buildEnd failed (ssr):\n{e}");
        }
    }

    strip_css_hash_markers(&mut output, out_dir)?;
    let mut emitted: Vec<(String, usize)> = Vec::new();
    let mut rolldown_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    for asset in &output.assets {
        match asset {
            rolldown_common::Output::Chunk(c) => {
                emitted.push((c.filename.to_string(), c.code.len()));
            }
            rolldown_common::Output::Asset(a) => {
                let name = a.filename.to_string();
                if emit_assets || name.ends_with(".map") {
                    rolldown_files.insert(name.clone());
                    emitted.push((name, a.source.as_bytes().len()));
                } else {
                    // vite:asset's generateBundle deletes it from the bundle.
                    let _ = fs::remove_file(out_dir.join(&name));
                }
            }
        }
    }
    if emit_assets {
        // css-post's renderChunk: each chunk's stylesheet, as the client
        // build emits them, or the one `style.css` under `cssCodeSplit:
        // false`.
        let css_resolve = css_resolve_of(root, config, "ssr", is_production);
        let css_asset_opts = CssAssetOpts {
            inline_limit: assets_inline_limit_of(config),
            asset_names: Some(asset_names_pattern.as_str()),
            resolve: css_resolve.as_ref(),
            known_assets: None,
            url_base: None,
            urls: Some(&built_urls),
            host: None,
            emitter: None,
        };
        if css_split {
            let mut manifest_entries: Vec<ManifestEntry> = Vec::new();
            let mut manifest_assets: Vec<ManifestAsset> = Vec::new();
            let mut chunk_css_assets: Vec<(String, Vec<String>)> = Vec::new();
            emit_split_css_files(
                &output,
                &collected_css,
                out_dir,
                root,
                &base,
                css_asset_opts,
                &sheet_registry,
                &rolldown_files,
                &mut emitted,
                &mut manifest_entries,
                &mut manifest_assets,
                &mut None,
                &mut chunk_css_assets,
            )?;
        } else {
            let css_entries = collected_css.lock().unwrap().clone();
            if !css_entries.is_empty() {
                let css_entries = css_bundle_order(&output.assets, css_entries);
                let mut seen_assets: std::collections::HashMap<PathBuf, String> =
                    std::collections::HashMap::new();
                let combined: String = css_entries
                    .iter()
                    .map(|(src, css)| {
                        let dir = Path::new(&**src)
                            .parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| root.to_path_buf());
                        rebase_css_urls(
                            css,
                            &dir,
                            out_dir,
                            &base,
                            css_asset_opts,
                            &mut emitted,
                            &mut seen_assets,
                        )
                    })
                    .collect::<Vec<_>>()
                    .concat();
                let mut combined = chunk_css_asset(&combined, &css_asset_opts.resolve)?;
                let hash = css_asset_hash(&combined);
                combined.push_str(VITE_CSS_HASH_MARKER);
                let css_name = render_asset_name(css_asset_opts.asset_names, "style", &hash, "css");
                if let Some(parent) = out_dir.join(&css_name).parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(out_dir.join(&css_name), &combined)?;
                emitted.push((css_name, combined.len()));
            }
        }
    }
    // An SSR build emits no stylesheet, so the StyleX plugin's sheet takes
    // its writeBundle fallback there too.
    if let Some(plugin) = &stylex {
        let sheet = crate::stylex_plugin::stylesheet(plugin, root)?;
        write_stylex_fallback(out_dir, sheet, &mut emitted)?;
    }
    println!("oj build (ssr): {}", out_dir.display());
    print_build_report(
        &BuildReport {
            root,
            out_dir,
            report_gzip: oj_config::build_report_compressed_size(config),
            modules: module_count(&output),
            chunk_limit: None,
            started,
        },
        &mut emitted,
    );
    if let Some(failure) = built_urls.failure() {
        bail!("{failure}");
    }
    Ok(ssr_entry_file)
}

const OJ_SERVER_FNS_JS: &str = r#"const mods = import.meta.glob("./src/**/*.server.*");
const norm = (s) => String(s).replace(/^\.?\/+/, "");
export async function dispatch(url, name, args) {
  const want = norm(url);
  const key = Object.keys(mods).find((k) => norm(k) === want);
  if (!key) throw new Error("oj: no server module " + url);
  const m = await mods[key]();
  const fn = name === "default" ? m.default : m[name];
  if (typeof fn !== "function") throw new Error("oj: no server function " + name + " in " + url);
  return fn(...(Array.isArray(args) ? args : []));
}
"#;

fn has_server_modules(root: &Path) -> bool {
    fn walk(dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if walk(&p) {
                    return true;
                }
            } else if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                [".server.ts", ".server.tsx", ".server.js", ".server.jsx"]
                    .iter()
                    .any(|s| n.ends_with(s))
            }) {
                return true;
            }
        }
        false
    }
    walk(&root.join("src"))
}

async fn build_server_fns(
    root: &Path,
    out_dir: &Path,
    config: &oj_config::OjConfig,
    app_env: &oj_env::AppEnv,
    rolldown: &tokio::runtime::Handle,
) -> anyhow::Result<()> {
    use rolldown::{IsExternal, Platform};
    let node_env = app_env.node_env().to_string();
    let is_production = app_env.is_production();
    let entry_path = root.join("_oj_server_fns_entry.tsx");
    fs::write(&entry_path, OJ_SERVER_FNS_JS)?;
    let collected: CollectedCss = Arc::new(Mutex::new(Vec::new()));
    let ext_rule = Arc::new(oj_config::ssr_externals(config));
    let dep_resolver = Arc::new(oj_server::ssr_resolver(root, config));
    let resolve_root = root.to_path_buf();
    let external = IsExternal::Fn(Some(Arc::new(move |spec: &str, _i, resolved: bool| {
        let in_node_modules = resolved && spec.contains("node_modules");
        // As in build_ssr: a dependency whose resolved file is not JavaScript
        // (a stylesheet, raw TypeScript/JSX) bundles even when its package is
        // configured external (Vite's canExternalizeFile), since plain Node
        // cannot load it — but
        // an id listed VERBATIM in `ssr.external` is forced external, as in Vite.
        let ext = ext_rule.is_external(spec, in_node_modules).unwrap_or(false)
            && if resolved {
                crate::start_host::can_externalize_file(spec)
            } else {
                ext_rule.external.iter().any(|e| e == spec)
                    || dep_resolver
                        .resolve(&resolve_root, spec)
                        .map(|p| crate::start_host::can_externalize_file(&p.to_string_lossy()))
                        .unwrap_or(true)
            };
        Box::pin(async move { Ok(ext) })
    })));
    let result = async {
        // The ssr environment's `resolve.dedupe`, as in the server bundle.
        let mut plugins: Vec<SharedPluginable> =
            dedupe_plugin(root, oj_config::environment_dedupe(config, "ssr"))
                .into_iter()
                .collect();
        plugins.push(Pluginable::new_shared(OjCssPlugin {
            collected: Arc::clone(&collected),
            root: root.to_path_buf(),
            routes_id: routes_module_id(root),
            has_postcss: oj_server::has_postcss_config(root),
            inline_limit: 4096,
            client: false,
            resolve: css_resolve_of(root, config, "ssr", is_production),
            base: decoded_base(config.base.as_deref().unwrap_or("/"))?,
            urls: BuiltUrls::plain(&decoded_base(config.base.as_deref().unwrap_or("/"))?, true),
            host: None,
            css_transform_enabled: Arc::new(tokio::sync::OnceCell::new()),
            css: Arc::new(css_only_config(config.css.clone())),
            json: oj_config::json_options(config),
            glob_paths: glob_paths_resolver(root, config, "ssr"),
            html_inline: Arc::new(Mutex::new(std::collections::HashMap::new())),
            worker: None,
            worker_bundles: Default::default(),
            worker_chain: Default::default(),
            pages: Default::default(),
            chunk_css_hashing: None,
            url_sheets: None,
            sheet_registry: None,
            url_postfixes: Default::default(),
            file_url_assets: Default::default(),
            emit: None,
            sheets_record: None,
            rendered: Default::default(),
        }));
        let mut bundler = BundlerBuilder::default()
            .with_plugins(plugins)
            .with_options(BundlerOptions {
                input: Some(vec![InputItem {
                    name: Some("_oj_server_fns".to_string()),
                    import: "./_oj_server_fns_entry.tsx".to_string(),
                }]),
                cwd: Some(root.to_path_buf()),
                dir: Some(out_dir.display().to_string()),
                platform: Some(Platform::Node),
                external: Some(external),
                format: Some(OutputFormat::Esm),
                entry_filenames: Some("_oj_server_fns.mjs".to_string().into()),
                chunk_filenames: Some("_oj_server_fns-[hash].mjs".to_string().into()),
                top_level_var: Some(true),
                minify: Some(RawMinifyOptions::Bool(false)),
                transform: transform_options(config, is_production, "ssr"),
                define: Some({
                    let mut pairs = node_env_defines(&node_env);
                    pairs.push(import_meta_hot_define());
                    pairs.push(("import.meta.env.SSR".to_string(), "true".to_string()));
                    pairs.into_iter().collect()
                }),
                ..Default::default()
            })
            .build()
            .map_err(rolldown_failure!("server-fns init failed"))?;
        on_rolldown(rolldown, bundler.write())
            .await
            .map_err(rolldown_failure!("server-fns build failed"))?;
        on_rolldown(rolldown, bundler.close())
            .await
            .map_err(|errs| anyhow::anyhow!("server-fns close failed:\n{errs:?}"))?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let _ = fs::remove_file(&entry_path);
    result
}

const PRERENDER_JS: &str = r#"import * as entry from "./entry-server.mjs";
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const CLIENT_JS = "__CLIENT_JS__";
const CLIENT_CSS = "__CLIENT_CSS__";
const serialize = (d) => JSON.stringify(d ?? null).replace(/</g, "\\u003c");
// Injected by the build (the script runs on the embedded engine, not argv).
const paths = __PATHS__;
const root = dirname(fileURLToPath(import.meta.url));

// Called by the engine (`JsEngine::call` settles on the returned promise; an
// eval would instead wait out an event loop the server bundle keeps alive).
export async function run() {
  for (const url of paths) {
    const data = typeof entry.load === "function" ? await entry.load(url) : null;
    const routeHead = typeof entry.head === "function" ? String(await entry.head(url, data)) : "";
    const body = await renderFull(url, data);
    const html =
      '<!doctype html><html><head><meta charset="utf-8">' +
      routeHead +
      `<script>window.__OJ_DATA__=${serialize(data)}</script>` +
      (CLIENT_CSS ? `<link rel="stylesheet" href="${CLIENT_CSS}">` : "") +
      `<script type="module" src="${CLIENT_JS}"></script></head><body><div id="app">` +
      body +
      "</div></body></html>";
    const file = url === "/" ? "index.html" : join(url.replace(/^\/+/, ""), "index.html");
    const dest = join(root, file);
    await mkdir(dirname(dest), { recursive: true });
    await writeFile(dest, html);
    console.error(`oj prerender: ${url} -> ${file}`);
  }
  return true;
}

async function renderFull(url, data) {
  if (typeof entry.renderStream === "function") {
    const stream = await entry.renderStream(url, data);
    const reader = stream.getReader();
    const dec = new TextDecoder();
    let out = "";
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      out += dec.decode(value, { stream: true });
    }
    return out;
  }
  return await entry.render(url, data);
}
"#;

const SSR_PROD_SERVER: &str = r#"import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { dirname, join, normalize } from "node:path";
import * as entry from "./entry-server.mjs";
import { dispatch as __ojDispatch } from "./_oj_server_fns.mjs";

const root = dirname(fileURLToPath(import.meta.url));
const PORT = process.env.PORT || 5180;
const CLIENT_JS = "__CLIENT_JS__";
const CLIENT_CSS = "__CLIENT_CSS__";
const TAIL = "</div></body></html>";
const TYPES = { ".js": "text/javascript", ".css": "text/css", ".map": "application/json" };
const serialize = (data) => JSON.stringify(data ?? null).replace(/</g, "\\u003c");
const readBody = (req) =>
  new Promise((resolve) => {
    let b = "";
    req.on("data", (c) => (b += c));
    req.on("end", () => resolve(b));
  });

createServer(async (req, res) => {
  const url = req.url.split("?")[0];
  if (req.method === "POST" && url === "/__oj_fn") {
    try {
      const { module, name, args } = JSON.parse(await readBody(req));
      const result = await __ojDispatch(module, name, args);
      res.writeHead(200, { "content-type": "application/json" });
      return void res.end(JSON.stringify(result ?? null));
    } catch (e) {
      res.writeHead(500, { "content-type": "text/plain" });
      return void res.end(String((e && e.stack) || e));
    }
  }
  if (url.startsWith("/assets/")) {
    const file = normalize(join(root, url));
    if (!file.startsWith(root)) return void res.writeHead(403).end();
    try {
      const buf = await readFile(file);
      res.writeHead(200, { "content-type": TYPES[file.slice(file.lastIndexOf("."))] || "application/octet-stream" });
      return void res.end(buf);
    } catch {
      return void res.writeHead(404).end();
    }
  }
  try {
    const wantsData = Boolean(req.headers["oj-loader"]);
    const load = () => (typeof entry.load === "function" ? entry.load(url) : null);
    if (req.method === "POST") {
      if (typeof entry.action === "function") await entry.action(url, await readBody(req));
      if (wantsData) {
        const body = serialize(await load());
        res.writeHead(200, { "content-type": "application/json" });
        return void res.end(body);
      }
      return void res.writeHead(303, { location: url }).end();
    }
    if (wantsData) {
      const body = serialize(await load());
      res.writeHead(200, { "content-type": "application/json" });
      return void res.end(body);
    }
    const data = await load();
    const json = serialize(data);
    const routeHead = typeof entry.head === "function" ? String(await entry.head(url, data)) : "";
    const HEAD =
      '<!doctype html><html><head><meta charset="utf-8">' +
      routeHead +
      `<script>window.__OJ_DATA__=${json}</script>` +
      (CLIENT_CSS ? `<link rel="stylesheet" href="${CLIENT_CSS}">` : "") +
      `<script type="module" src="${CLIENT_JS}"></script></head><body><div id="app">`;
    const stream = await entry.renderStream(url, data);
    res.writeHead(200, { "content-type": "text/html; charset=utf-8", "transfer-encoding": "chunked" });
    res.write(HEAD);
    const reader = stream.getReader();
    const dec = new TextDecoder();
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      res.write(dec.decode(value, { stream: true }));
    }
    res.write(TAIL);
    res.end();
  } catch (e) {
    res.writeHead(500, { "content-type": "text/html" }).end(`<pre>${String((e && e.stack) || e)}</pre>`);
  }
}).listen(PORT, () => console.log(`oj ssr server on http://localhost:${PORT}`));
"#;

const SSR_WORKER_ENTRY: &str = r#"import * as entry from "./entry-server.mjs";
import { dispatch as __ojDispatch } from "./_oj_server_fns.mjs";

const CLIENT_JS = "__CLIENT_JS__";
const CLIENT_CSS = "__CLIENT_CSS__";
const serialize = (d) => JSON.stringify(d ?? null).replace(/</g, "\\u003c");
const enc = new TextEncoder();

export default {
  async fetch(request) {
    const url = new URL(request.url).pathname;
    if (request.method === "POST" && url === "/__oj_fn") {
      try {
        const { module, name, args } = await request.json();
        return Response.json(await __ojDispatch(module, name, args));
      } catch (e) {
        return new Response(String((e && e.stack) || e), { status: 500 });
      }
    }
    const wantsData = Boolean(request.headers.get("oj-loader"));
    const load = () => (typeof entry.load === "function" ? entry.load(url) : null);
    if (request.method === "POST") {
      if (typeof entry.action === "function") await entry.action(url, await request.text());
      if (wantsData) return Response.json(await load());
      return new Response(null, { status: 303, headers: { location: url } });
    }
    if (wantsData) return Response.json(await load());
    const data = await load();
    const routeHead = typeof entry.head === "function" ? String(await entry.head(url, data)) : "";
    const HEAD =
      '<!doctype html><html><head><meta charset="utf-8">' +
      routeHead +
      `<script>window.__OJ_DATA__=${serialize(data)}</script>` +
      (CLIENT_CSS ? `<link rel="stylesheet" href="${CLIENT_CSS}">` : "") +
      `<script type="module" src="${CLIENT_JS}"></script></head><body><div id="app">`;
    const stream = await entry.renderStream(url, data);
    const body = new ReadableStream({
      async start(controller) {
        controller.enqueue(enc.encode(HEAD));
        const reader = stream.getReader();
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          controller.enqueue(value);
        }
        controller.enqueue(enc.encode("</div></body></html>"));
        controller.close();
      },
    });
    return new Response(body, { headers: { "content-type": "text/html; charset=utf-8" } });
  },
};
"#;

pub(crate) fn derive_client_entry(root: &Path, server_entry: &str) -> Option<String> {
    let file = Path::new(server_entry).file_name()?.to_str()?;
    if !file.contains("server") {
        return None;
    }
    let client_file = file.replace("server", "client");
    let client_rel = match Path::new(server_entry).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            format!("{}/{}", dir.to_string_lossy(), client_file)
        }
        _ => client_file,
    };
    root.join(&client_rel).is_file().then_some(client_rel)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_ssr_app(
    root: &Path,
    out_dir: &Path,
    entries: &[(String, String)],
    mode: &str,
    config: &oj_config::OjConfig,
    app_env: &oj_env::AppEnv,
    minify: bool,
    sourcemap: oj_config::Sourcemap,
    prerender: Option<Vec<String>>,
    empty_out_dir: Option<bool>,
    cli: &CliOptions,
    rolldown: &tokio::runtime::Handle,
) -> anyhow::Result<()> {
    prepare_out_dir(root, out_dir, empty_out_dir)?;
    copy_public_into(root, config, out_dir)?;

    let ssr_entry = build_ssr(
        root, out_dir, entries, mode, config, app_env, sourcemap, cli, rolldown,
    )
    .await?;
    // The server templates import the SSR entry by Vite's name for it.
    let ssr_entry_import = format!("./{ssr_entry}");

    let Some(entry) = entries.first().map(|(_, path)| path.as_str()) else {
        return Ok(());
    };
    let Some(client_entry) = derive_client_entry(root, entry) else {
        println!("oj build (ssr): server bundle only (no *-client sibling to hydrate)");
        return Ok(());
    };
    let (js, css) = build_client_entry(
        root,
        out_dir,
        &client_entry,
        mode,
        config,
        app_env,
        minify,
        sourcemap,
        cli,
        rolldown,
    )
    .await?;

    build_server_fns(root, out_dir, config, app_env, rolldown).await?;
    if has_server_modules(root) {
        println!(
            "  {:>9}  _oj_server_fns.mjs",
            human_bytes(OJ_SERVER_FNS_JS.len())
        );
    }

    let server = SSR_PROD_SERVER
        .replace("./entry-server.mjs", &ssr_entry_import)
        .replace("__CLIENT_JS__", &js)
        .replace("__CLIENT_CSS__", css.as_deref().unwrap_or(""));
    fs::write(out_dir.join("server.mjs"), server)?;
    println!("  {:>9}  server.mjs", human_bytes(SSR_PROD_SERVER.len()));

    let worker = SSR_WORKER_ENTRY
        .replace("./entry-server.mjs", &ssr_entry_import)
        .replace("__CLIENT_JS__", &js)
        .replace("__CLIENT_CSS__", css.as_deref().unwrap_or(""));
    fs::write(out_dir.join("worker.mjs"), worker)?;
    println!(
        "  {:>9}  worker.mjs (edge)",
        human_bytes(SSR_WORKER_ENTRY.len())
    );

    if let Some(paths) = prerender.filter(|p| !p.is_empty()) {
        let script = PRERENDER_JS
            .replace("./entry-server.mjs", &ssr_entry_import)
            .replace("__CLIENT_JS__", &js)
            .replace("__CLIENT_CSS__", css.as_deref().unwrap_or(""))
            .replace("__PATHS__", &serde_json::to_string(&paths)?);
        let script_path = out_dir.join("_oj_prerender.mjs");
        fs::write(&script_path, script)?;
        // Runs on the embedded engine: the built server bundle imports its
        // externals from node_modules via byonm, as it did under node.
        let mut engine_config = oj_js::EngineConfig::new(root);
        engine_config.code_cache_dir = Some(oj_server::engine_code_cache_dir(root));
        let engine = oj_js::JsEngine::spawn(engine_config, None, None)
            .map_err(|e| anyhow::anyhow!("prerender engine: {e}"))?;
        let result = engine
            .call(
                script_path.to_string_lossy().into_owned(),
                "run",
                Vec::new(),
                None,
            )
            .await;
        let _ = fs::remove_file(&script_path);
        if let Err(e) = result {
            bail!("prerender failed: {e}");
        }
    }
    println!("  run: node {}", out_dir.join("server.mjs").display());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn build_client_entry(
    root: &Path,
    out_dir: &Path,
    entry: &str,
    mode: &str,
    config: &oj_config::OjConfig,
    app_env: &oj_env::AppEnv,
    minify: bool,
    sourcemap: oj_config::Sourcemap,
    cli: &CliOptions,
    rolldown: &tokio::runtime::Handle,
) -> anyhow::Result<(String, Option<String>)> {
    let entry_import = if entry.starts_with('.') {
        entry.to_string()
    } else {
        format!("./{entry}")
    };
    let stem = Path::new(entry)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("client")
        .to_string();
    let collected_css: CollectedCss = Arc::new(Mutex::new(Vec::new()));

    let node_env = app_env.node_env().to_string();
    let is_production = app_env.is_production();
    let client_base = decoded_base(config.base.as_deref().unwrap_or("/"))?;
    let assets_dir = oj_config::build_assets_dir(config);
    let plugin_host = user_plugin_host(
        PluginsFrom::Probe(cli.config.as_deref()),
        root,
        &client_base,
        &serde_json::json!(config.define),
        &serde_json::json!(config.environments),
        "client",
        mode,
    )
    .await?;
    install_build_resolvers(&plugin_host, root, config, "client");
    let plugin_defines = plugin_config_defines(&plugin_host).await;
    let env_delta = plugin_env_delta(&plugin_host).await;
    let emit = Arc::new(EmitState::new(root.to_path_buf()));
    let mut oj_plugins: Vec<SharedPluginable> = resolve_plugins(root, config);
    let stylex =
        oj_server::stylex::plugin_for(root, config, "build").map_err(|e| anyhow::anyhow!(e))?;
    if let Some(plugin) = &stylex {
        oj_plugins.push(crate::stylex_plugin::transform_for_build(plugin));
    }
    if let Some(host) = &plugin_host {
        oj_plugins.push(Pluginable::new_shared(OjUserPlugin::new(
            Arc::clone(host),
            Arc::clone(&emit),
            host.build_hook_plan().await,
            bundle_graph::jsx_config(config),
        )));
    }
    oj_plugins.extend(tsconfig_paths_plugin(root, config, "client", false));
    oj_plugins.extend(dedupe_plugin(
        root,
        oj_config::environment_dedupe(config, "client"),
    ));
    oj_plugins.push(Pluginable::new_shared(OjCssPlugin {
        collected: Arc::clone(&collected_css),
        root: root.to_path_buf(),
        routes_id: routes_module_id(root),
        has_postcss: oj_server::has_postcss_config(root),
        // A library inlines every asset (vite:asset's shouldInline under
        // `build.lib`), whatever `assetsInlineLimit` says.
        inline_limit: u64::MAX,
        client: true,
        resolve: css_resolve_of(root, config, "client", is_production),
        base: decoded_base(config.base.as_deref().unwrap_or("/"))?,
        urls: BuiltUrls::new(
            &decoded_base(config.base.as_deref().unwrap_or("/"))?,
            plugin_host.as_ref(),
            oj_config::render_built_url_fn(config),
            false,
        ),
        host: plugin_host.clone(),
        css_transform_enabled: Arc::new(tokio::sync::OnceCell::new()),
        css: Arc::new(css_only_config(config.css.clone())),
        json: oj_config::json_options(config),
        glob_paths: glob_paths_resolver(root, config, "client"),
        html_inline: Arc::new(Mutex::new(std::collections::HashMap::new())),
        worker: None,
        worker_bundles: Default::default(),
        worker_chain: Default::default(),
        pages: Default::default(),
        chunk_css_hashing: None,
        url_sheets: None,
        sheet_registry: None,
        url_postfixes: Default::default(),
        file_url_assets: Default::default(),
        emit: Some(Arc::clone(&emit)),
        sheets_record: None,
        rendered: Default::default(),
    }));

    oj_plugins.push(Pluginable::new_shared(ViteLoadFallback));
    let sourcemap_ov = ro_sourcemap_options(oj_config::rolldown_options(config));
    let mut bundler = BundlerBuilder::default()
        .with_plugins(oj_plugins)
        .with_options(BundlerOptions {
            input: Some(vec![InputItem {
                name: Some(stem),
                import: entry_import,
            }]),
            cwd: Some(root.to_path_buf()),
            dir: Some(out_dir.display().to_string()),
            resolve: rolldown_resolve_for(root, config, "client", is_production),
            tsconfig: build_tsconfig(config),
            transform: transform_options(config, is_production, "client"),
            entry_filenames: Some(
                oj_config::assets_dir_path(&assets_dir, "[name]-[hash].js").into(),
            ),
            chunk_filenames: Some(
                oj_config::assets_dir_path(&assets_dir, "[name]-[hash].js").into(),
            ),
            minify: Some(rolldown_minify(
                oj_config::environment_build_bool(config, "client", "minify").unwrap_or(minify),
            )),
            sourcemap: env_sourcemap(config, "client", sourcemap),
            sourcemap_ignore_list: sourcemap_ov.ignore_list,
            sourcemap_debug_ids: sourcemap_ov.debug_ids,
            sourcemap_base_url: sourcemap_ov.base_url,
            sourcemap_exclude_sources: sourcemap_ov.exclude_sources,
            define: Some({
                let mut pairs = process_env_defines(&node_env);
                pairs.push(import_meta_hot_define());
                pairs.extend(app_env.import_meta_env_defines(
                    oj_env::get(),
                    &env_delta,
                    &client_base,
                    false,
                ));
                pairs.push(("import.meta.env.*".into(), "undefined".into()));
                pairs.extend(oj_config::config_defines(config));
                pairs.extend(oj_config::environment_defines(config, "client"));
                pairs.extend(plugin_defines);
                oj_env::fold_env_keys_into_object(pairs)
                    .into_iter()
                    .collect()
            }),
            ..Default::default()
        })
        .build()
        .map_err(rolldown_failure!("rolldown init failed"))?;

    let output = match on_rolldown(rolldown, bundler.write())
        .await
        .map_err(rolldown_failure!("client build failed"))
    {
        Ok(output) => output,
        Err(err) => return Err(fail_with_plugin_hooks(err, &plugin_host).await),
    };
    on_rolldown(rolldown, bundler.close())
        .await
        .map_err(|errs| anyhow::anyhow!("client close failed:\n{errs:?}"))?;

    if let Some(host) = &plugin_host {
        if let Err(e) = host.build_end(None).await {
            bail!("plugin buildEnd failed (client):\n{e}");
        }
    }

    let mut js = None;
    for asset in &output.assets {
        if let rolldown_common::Output::Chunk(c) = asset {
            if c.is_entry {
                js = Some(with_base(&c.filename, &client_base));
            }
        }
    }
    let js = js.ok_or_else(|| anyhow::anyhow!("client build produced no entry chunk"))?;

    let mut css_entries = collected_css.lock().unwrap().clone();
    let stylex_css = match &stylex {
        Some(plugin) => crate::stylex_plugin::stylesheet(plugin, root)?,
        None => None,
    };
    let css = if css_entries.is_empty() && stylex_css.is_none() {
        None
    } else {
        css_entries.sort();
        let combined: String = css_entries
            .into_iter()
            .map(|(_, css)| css)
            .collect::<Vec<_>>()
            .concat();
        let resolve = css_resolve_of(root, config, "client", is_production);
        let combined = chunk_css_asset(&combined, &resolve.as_ref())?;
        let hash = css_asset_hash(&combined);
        let combined = append_stylex(combined, stylex_css.as_deref());
        let name = oj_config::assets_dir_path(&assets_dir, &format!("style-{}.css", &hash[..8]));
        if let Some(parent) = out_dir.join(&name).parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(out_dir.join(&name), combined)?;
        Some(with_base(&name, &client_base))
    };
    Ok((js, css))
}

#[allow(clippy::too_many_arguments)]
async fn build_library(
    root: &Path,
    out_dir: &Path,
    config: &oj_config::OjConfig,
    lib: oj_config::LibConfig,
    app_env: &oj_env::AppEnv,
    minify: bool,
    sourcemap: oj_config::Sourcemap,
    rolldown: &tokio::runtime::Handle,
    cli: &CliOptions,
    mode: &str,
    package: Option<&oj_config::PackageBuild>,
) -> anyhow::Result<()> {
    let is_production = app_env.is_production();
    // Vite builds a library with the app's plugins, as any build. A package
    // build reads `oj.plugins.mjs` (or `--config`), never a vite.config that
    // happens to sit beside it: that one configures the app, not the package.
    // `package.plugins` names another module for one build, or none.
    let package_plugins = package.map(|p| &p.plugins);
    let plugin_host = match package_plugins {
        Some(oj_config::PackagePlugins::None) => None,
        Some(oj_config::PackagePlugins::Default)
            if cli.config.is_none() && oj_server::plugins::plugins_file(root).is_none() =>
        {
            None
        }
        _ => {
            user_plugin_host(
                match package_plugins {
                    Some(oj_config::PackagePlugins::File(file)) => PluginsFrom::File(file),
                    _ => PluginsFrom::Probe(cli.config.as_deref()),
                },
                root,
                &normalize_base(config.base.as_deref().unwrap_or("/")),
                &serde_json::json!(config.define),
                &serde_json::json!(config.environments),
                "client",
                mode,
            )
            .await?
        }
    };
    install_build_resolvers(&plugin_host, root, config, "client");
    // The plugins' config() hooks' `define` and env changes, as for any build.
    let plugin_defines = plugin_config_defines(&plugin_host).await;
    let env_delta = plugin_env_delta(&plugin_host).await;
    let emit = Arc::new(EmitState::new(root.to_path_buf()));
    // Vite resolves each entry against the root (`path.resolve(root, entry)`):
    // an absolute path stands as written.
    let import_of = |p: &str| {
        if p.starts_with('.') || Path::new(p).is_absolute() {
            p.to_string()
        } else {
            format!("./{p}")
        }
    };
    let stem_of = |p: &str| {
        Path::new(p)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("index")
            .to_string()
    };
    // Vite: a string entry is named by its stem, a list by each stem, an object
    // by its aliases (`resolveRolldownOptions`).
    let entries: Vec<(String, String)> = match &lib.entry {
        oj_config::LibEntry::One(p) => vec![(stem_of(p), import_of(p))],
        oj_config::LibEntry::Many(ps) => ps.iter().map(|p| (stem_of(p), import_of(p))).collect(),
        oj_config::LibEntry::Named(m) => m.iter().map(|(k, p)| (k.clone(), import_of(p))).collect(),
    };
    if entries.is_empty() {
        bail!("build.lib.entry resolved to no entries");
    }
    let multiple = entries.len() > 1;
    // Vite's `resolveLibFilename`: `fileName`, else the (unscoped) package.json
    // name for a single string entry, else the entry's own name; the extension
    // follows the package `type` (`resolveOutputJsExtension`).
    let pkg: Option<serde_json::Value> = fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let pkg_type_module = pkg
        .as_ref()
        .and_then(|p| p.get("type"))
        .and_then(|t| t.as_str())
        .is_some_and(|t| t == "module");
    let pkg_name = pkg
        .as_ref()
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(|n| {
            n.strip_prefix('@')
                .and_then(|s| s.split_once('/'))
                .map(|(_, rest)| rest)
                .unwrap_or(n)
                .to_string()
        });
    let single_string_entry = matches!(lib.entry, oj_config::LibEntry::One(_));
    let base_name: Option<String> = match (&lib.file_name, multiple) {
        (Some(f), false) => Some(f.clone()),
        (Some(_), true) => {
            eprintln!("oj build: (!) build.lib.fileName is ignored with multiple entries; each entry keeps its own name");
            None
        }
        (None, false) if single_string_entry && pkg.is_some() => Some(
            pkg_name
                .clone()
                .ok_or_else(|| anyhow::anyhow!("Name in package.json is required if option \"build.lib.fileName\" is not provided."))?,
        ),
        (None, false) => Some(entries[0].0.clone()),
        (None, true) => None,
    };
    let js_ext = |fmt: &str| -> &'static str {
        // A package takes tsdown's table (`fixedExtension`); a library Vite's
        // `resolveOutputJsExtension`.
        if let Some(pkg) = package {
            return oj_config::js_extension(fmt, pkg_type_module, pkg.fixed_extension);
        }
        if pkg_type_module {
            if matches!(fmt, "cjs" | "umd") {
                "cjs"
            } else {
                "js"
            }
        } else if matches!(fmt, "es" | "esm") {
            "mjs"
        } else {
            "js"
        }
    };
    // Vite's `resolveBuildOutputs`: default formats are es+umd for one entry and
    // es+cjs for several; umd/iife need a single entry and `build.lib.name`.
    let formats = lib.formats.clone().unwrap_or_else(|| {
        if multiple {
            vec!["es".into(), "cjs".into()]
        } else {
            vec!["es".into(), "umd".into()]
        }
    });
    for fmt in &formats {
        if lib_format(fmt).is_none() {
            bail!("unknown lib format: {fmt} (es, cjs, umd, iife)");
        }
        if matches!(fmt.as_str(), "umd" | "iife") {
            if multiple {
                bail!("Multiple entry points are not supported when output formats include \"umd\" or \"iife\".");
            }
            // tsdown leaves `globalName` to rolldown, which asks for one only
            // when the bundle exports something.
            if lib.name.is_none() && package.is_none() {
                bail!("Option \"build.lib.name\" is required when output formats include \"umd\" or \"iife\".");
            }
        }
    }

    prepare_out_dir(
        root,
        out_dir,
        config.build.as_ref().and_then(|b| b.empty_out_dir),
    )?;
    copy_public_into(root, config, out_dir)?;
    let started = Instant::now();
    let collected_css: CollectedCss = Arc::new(Mutex::new(Vec::new()));
    let mut emitted: Vec<(String, usize)> = Vec::new();
    let mut lib_modules = 0usize;
    // The StyleX plugin, one instance across the formats: each records the
    // same modules' rules again.
    let stylex =
        oj_server::stylex::plugin_for(root, config, "build").map_err(|e| anyhow::anyhow!(e))?;

    // Vite builds a library one rolldown build per format over the same
    // plugins: buildStart, buildEnd, renderStart and generateBundle per
    // format, closeBundle once at the end, failed or not.
    let mut bundlers = Vec::new();
    let ro_opts = oj_config::rolldown_options(config);
    let sourcemap_ov = ro_sourcemap_options(ro_opts);
    // The config's `rollupOptions.external` and `output.*` apply to a library
    // as to any build (Vite spreads them over its own output options).
    let externals = ro_external(ro_opts);
    let out_ov = ro_output_overrides(ro_opts);
    // The node_modules packages a package build bundled, by name, for
    // `deps.onlyBundle`.
    let mut bundled_deps: std::collections::BTreeSet<String> = Default::default();
    let built: anyhow::Result<()> = async {
        for (i, fmt) in formats.iter().enumerate() {
            let format = match fmt.as_str() {
                "es" | "esm" => OutputFormat::Esm,
                "cjs" => OutputFormat::Cjs,
                "umd" => OutputFormat::Umd,
                _ => OutputFormat::Iife,
            };
            let ext = js_ext(fmt);
            // `name.js` / `name.cjs` for es and cjs, `name.umd.js` / `name.iife.js`
            // otherwise (Vite `resolveLibFilename`).
            let name_pattern = base_name.clone().unwrap_or_else(|| "[name]".to_string());
            let format_suffix = if matches!(fmt.as_str(), "es" | "esm" | "cjs") {
                String::new()
            } else {
                format!(".{fmt}")
            };
            let entry_file = match package.and_then(|p| p.entry_file_names.clone()) {
                Some(named) => named,
                None => format!("{name_pattern}{format_suffix}.{ext}"),
            };
            // tsdown: `[name]{suffix}-[hash]` unless `hash: false`; Vite:
            // `[name]-[hash]`.
            let chunk_file = match package {
                Some(p) if !p.hash => format!("[name]{format_suffix}.{ext}"),
                Some(_) => format!("[name]{format_suffix}-[hash].{ext}"),
                None => format!("[name]-[hash].{ext}"),
            };
            // An ES library keeps its whitespace so `/* @__PURE__ */` annotations
            // survive for the consumer's tree-shaking (Vite `codegen: false`).
            let minify_opts = if matches!(
                oj_config::build_minifier(config),
                oj_config::Minifier::Esbuild
            ) {
                // vite:esbuild-transpile minifies each chunk in renderChunk;
                // rolldown's minifier on top would minify twice.
                RawMinifyOptions::Bool(false)
            } else if minify && matches!(fmt.as_str(), "es" | "esm") {
                RawMinifyOptions::Object(rolldown_common::RawMinifyOptionsDetailed {
                    mangle: Some(rolldown_common::RawMangleOptions::default()),
                    mangle_properties: None,
                    compress: Some(rolldown_common::RawCompressOptions::default()),
                    remove_whitespace: false,
                    ascii_only: false,
                })
            } else {
                rolldown_minify(minify)
            };

            let mut plugins: Vec<SharedPluginable> = resolve_plugins(root, config);
            if let Some(plugin) = &stylex {
                plugins.push(crate::stylex_plugin::transform_for_build(plugin));
            }
            if let Some(host) = &plugin_host {
                let user = OjUserPlugin::new(
                    Arc::clone(host),
                    Arc::clone(&emit),
                    host.build_hook_plan().await,
                    bundle_graph::jsx_config(config),
                );
                if i > 0 {
                    host.next_build()
                        .await
                        .map_err(|e| anyhow::anyhow!("plugin host: {e}"))?;
                }
                plugins.push(Pluginable::new_shared(user.with_build_end()));
            }
            plugins.extend(tsconfig_paths_plugin(root, config, "client", false));
            plugins.extend(dedupe_plugin(
                root,
                oj_config::environment_dedupe(config, "client"),
            ));
            plugins.push(Pluginable::new_shared(OjCssPlugin {
                collected: Arc::clone(&collected_css),
                root: root.to_path_buf(),
                routes_id: routes_module_id(root),
                has_postcss: oj_server::has_postcss_config(root),
                // Vite inlines every asset of a library build.
                inline_limit: u64::MAX,
                json: oj_config::json_options(config),
                glob_paths: glob_paths_resolver(root, config, "client"),
                client: true,
                resolve: css_resolve_of(root, config, "client", is_production),
                base: decoded_base(config.base.as_deref().unwrap_or("/"))?,
                urls: BuiltUrls::new(
                    &decoded_base(config.base.as_deref().unwrap_or("/"))?,
                    plugin_host.as_ref(),
                    oj_config::render_built_url_fn(config),
                    false,
                ),
                host: plugin_host.clone(),
                css_transform_enabled: Arc::new(tokio::sync::OnceCell::new()),
                css: Arc::new(css_only_config(config.css.clone())),
                html_inline: Arc::new(Mutex::new(std::collections::HashMap::new())),
                worker: None,
                worker_bundles: Default::default(),
                worker_chain: Default::default(),
                pages: Default::default(),
                chunk_css_hashing: None,
                url_sheets: None,
                sheet_registry: None,
                url_postfixes: Default::default(),
                file_url_assets: Default::default(),
                emit: None,
                sheets_record: None,
                rendered: Default::default(),
            }));
            plugins.push(Pluginable::new_shared(ViteLoadFallback));
            let es_lib = matches!(fmt.as_str(), "es" | "esm");
            let mut bundler = BundlerBuilder::default()
                .with_plugins(plugins)
                .with_options(BundlerOptions {
                    input: Some(
                        entries
                            .iter()
                            .map(|(name, import)| InputItem {
                                name: Some(name.clone()),
                                import: import.clone(),
                            })
                            .collect(),
                    ),
                    cwd: Some(root.to_path_buf()),
                    dir: Some(out_dir.display().to_string()),
                    // A package resolves as tsdown leaves rolldown to: the
                    // platform.s own conditions and main fields, no `browser`
                    // field map under `node`. A library takes Vite's client
                    // resolve, as any Vite build.
                    resolve: match package {
                        Some(_) => None,
                        None => rolldown_resolve_for(root, config, "client", is_production),
                    },
                    tsconfig: build_tsconfig(config),
                    format: Some(format),
                    // Vite's `topLevelVar: true`, on every build's output.
                    top_level_var: package.is_none().then_some(true),
                    // `output.name` is spread over `build.lib.name` in Vite.
                    name: out_ov.name.clone().or_else(|| lib.name.clone()),
                    // A package: tsdown's dependency rule, asked per
                    // specifier; a library: the config's `external` list.
                    external: match package {
                        Some(p) => Some(package_externals(&p.externals)),
                        None => (!externals.is_empty())
                            .then(|| rolldown::IsExternal::StringOrRegex(externals.clone())),
                    },
                    // tsdown: `platform` as configured (`node` by default), and
                    // `node` for the cjs file whatever it says; Vite: rolldown's
                    // browser default.
                    platform: package.map(|p| {
                        if fmt == "cjs" {
                            rolldown::Platform::Node
                        } else {
                            match p.platform {
                                oj_config::PackagePlatform::Node => rolldown::Platform::Node,
                                oj_config::PackagePlatform::Browser => rolldown::Platform::Browser,
                                oj_config::PackagePlatform::Neutral => rolldown::Platform::Neutral,
                            }
                        }
                    }),
                    treeshake: package
                        .and_then(|p| p.treeshake)
                        .map(rolldown_common::TreeshakeOptions::Boolean)
                        .unwrap_or_default(),
                    banner: addon_option(out_ov.banner.clone()),
                    footer: addon_option(out_ov.footer.clone()),
                    intro: addon_option(out_ov.intro.clone()),
                    outro: addon_option(out_ov.outro.clone()),
                    globals: out_ov.globals.clone().map(|g| {
                        rolldown_common::GlobalsOutputOption::FxHashMap(g.into_iter().collect())
                    }),
                    paths: out_ov.paths.clone().map(|p| {
                        rolldown_common::PathsOutputOption::FxHashMap(p.into_iter().collect())
                    }),
                    extend: out_ov.extend,
                    exports: out_ov.exports,
                    hash_characters: out_ov.hash_characters,
                    external_live_bindings: out_ov.external_live_bindings,
                    keep_names: out_ov.keep_names,
                    comments: Some(vite_output_comments_with(
                        minify,
                        es_lib,
                        out_ov.comments.as_ref(),
                    )),
                    preserve_entry_signatures: Some(
                        rolldown_common::PreserveEntrySignatures::Strict,
                    ),
                    entry_filenames: Some(entry_file.into()),
                    chunk_filenames: Some(chunk_file.into()),
                    asset_filenames: Some("[name].[ext]".to_string().into()),
                    code_splitting: matches!(fmt.as_str(), "umd" | "iife")
                        .then_some(rolldown_common::CodeSplittingMode::Bool(false)),
                    minify: Some(ro_output_minify(out_ov.minify.as_ref(), minify_opts)),
                    sourcemap: sourcemap_type(sourcemap),
                    sourcemap_ignore_list: sourcemap_ov.ignore_list.clone(),
                    sourcemap_debug_ids: sourcemap_ov.debug_ids,
                    sourcemap_base_url: sourcemap_ov.base_url.clone(),
                    sourcemap_exclude_sources: sourcemap_ov.exclude_sources,
                    transform: transform_options(config, is_production, "client"),
                    // Vite's define plugin adds no `process.env` defines for a library
                    // (define.ts: `if (!isBuildLib)`), and its identity define holds
                    // rolldown's own NODE_ENV replacement off (build.ts ~683), so
                    // `process.env.NODE_ENV` stays for the consumer's bundler;
                    // import.meta.env (a key the env has not: `undefined`) and the
                    // user's `define` apply.
                    define: Some({
                        // `import.meta.env.BASE_URL` is the resolved base for a
                        // library build too (config.ts: `BASE_URL: resolvedBase`).
                        // A package (tsdown) defines nothing of Vite's: its
                        // `import.meta.env` and `import.meta.hot` reads are the
                        // consumer's to resolve.
                        let mut pairs = if package.is_some() {
                            Vec::new()
                        } else {
                            let mut pairs = app_env.import_meta_env_defines(
                                oj_env::get(),
                                &env_delta,
                                &vite_base_url(config.base.as_deref().unwrap_or("/")),
                                false,
                            );
                            pairs.push(import_meta_hot_define());
                            pairs.push(("import.meta.env.*".into(), "undefined".into()));
                            pairs
                        };
                        pairs.push(node_env_identity_define());
                        pairs.extend(oj_config::config_defines(config));
                        pairs.extend(oj_config::environment_defines(config, "client"));
                        pairs.extend(plugin_defines.iter().cloned());
                        oj_env::fold_env_keys_into_object(pairs)
                            .into_iter()
                            .collect()
                    }),
                    ..Default::default()
                })
                .build()
                .map_err(rolldown_failure!("rolldown init failed"))?;

            let output = on_rolldown(rolldown, bundler.write()).await;
            bundlers.push(bundler);
            let output = output.map_err(rolldown_failure!("lib build ({fmt}) failed"))?;
            lib_modules += module_count(&output);
            for asset in &output.assets {
                if let rolldown_common::Output::Chunk(c) = asset {
                    emitted.push((c.filename.to_string(), c.code.len()));
                    if package.is_some() {
                        // tsdown's shebang plugin: an entry whose code
                        // starts with `#!` (a `bin`) is made executable.
                        #[cfg(unix)]
                        if c.is_entry && c.code.starts_with("#!") {
                            use std::os::unix::fs::PermissionsExt;
                            fs::set_permissions(
                                out_dir.join(c.filename.as_str()),
                                fs::Permissions::from_mode(0o755),
                            )?;
                        }
                        bundled_deps.extend(
                            c.modules
                                .keys
                                .iter()
                                .filter_map(|m| node_modules_package_of(m.as_ref())),
                        );
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    // closeBundle (each bundler's; the host runs the plugins' once).
    let mut closed = Ok(());
    for mut bundler in bundlers {
        let r = on_rolldown(rolldown, bundler.close()).await;
        if closed.is_ok() {
            closed = r;
        }
    }
    built?;
    closed.map_err(rolldown_failure!("lib build close failed"))?;
    // CSS a plugin routed through the vite:css-post shim joins the library's
    // stylesheet, replacing the sheet of a module oj compiled.
    if let Some(host) = &plugin_host {
        for (id, css) in host.get_plugin_css().await {
            let src = if id.is_empty() {
                root.join("__plugin_css__").display().to_string()
            } else {
                id.split(['?', '#']).next().unwrap_or(&id).to_string()
            };
            let mut collected = collected_css.lock().unwrap();
            match collected.iter_mut().find(|(k, _)| **k == *src) {
                Some(entry) => entry.1 = css.into(),
                None => collected.push((src.into(), css.into())),
            }
        }
    }

    let css_entries = collected_css.lock().unwrap().clone();
    let mut stylex_css = match &stylex {
        Some(plugin) => crate::stylex_plugin::stylesheet(plugin, root)?,
        None => None,
    };
    if !css_entries.is_empty() {
        let combined: String = css_entries
            .into_iter()
            .map(|(_, css)| css)
            .collect::<Vec<_>>()
            .concat();
        let resolve = css_resolve_of(root, config, "client", is_production);
        let combined = chunk_css_asset(&combined, &resolve.as_ref())?;
        let combined = append_stylex(combined, stylex_css.take().as_deref());
        // Vite: `build.lib.cssFileName`, else the library's file name / package name.
        let css_stem = lib
            .css_file_name
            .clone()
            .or_else(|| base_name.clone())
            .or_else(|| pkg_name.clone())
            .unwrap_or_else(|| "style".to_string());
        let css_name = format!("{css_stem}.css");
        fs::write(out_dir.join(&css_name), &combined)?;
        emitted.push((css_name, combined.len()));
    }
    write_stylex_fallback(out_dir, stylex_css, &mut emitted)?;

    match package {
        Some(pkg) => {
            // tsdown's `deps.onlyBundle`: a node_modules package in the bundle
            // that the list does not name fails the build.
            if let Some(allowed) = &pkg.only_bundle {
                let strays: Vec<&String> = bundled_deps
                    .iter()
                    .filter(|dep| !allowed.iter().any(|p| p.matches(dep)))
                    .collect();
                if !strays.is_empty() {
                    // tsdown fails in generateBundle, before anything is
                    // written; the bundle is on disk here, so what this build
                    // wrote goes, lest a `publish` after the failure ship it.
                    for (file, _) in &emitted {
                        let _ = fs::remove_file(out_dir.join(file));
                    }
                    bail!(
                        "oj build (package): {} bundled from node_modules but not in package.deps.onlyBundle; add {} there, declare {} as a dependency or peer dependency, or list {} under deps.neverBundle",
                        strays.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", "),
                        if strays.len() == 1 { "it" } else { "them" },
                        if strays.len() == 1 { "it" } else { "them" },
                        if strays.len() == 1 { "it" } else { "them" },
                    );
                }
            }
            if pkg.dts {
                package_dts::emit_declarations(
                    pkg,
                    root,
                    out_dir,
                    &entries,
                    &formats,
                    pkg_type_module,
                    &mut emitted,
                )?;
            }
            copy_package_files(pkg, out_dir, &mut emitted)?;
            match &pkg.label {
                Some(label) => println!("oj build (package {label}): {}", out_dir.display()),
                None => println!("oj build (package): {}", out_dir.display()),
            }
        }
        None => println!("oj build (library): {}", out_dir.display()),
    }
    print_build_report(
        &BuildReport {
            root,
            out_dir,
            report_gzip: oj_config::build_report_compressed_size(config),
            modules: lib_modules,
            chunk_limit: None,
            started,
        },
        &mut emitted,
    );
    Ok(())
}

/// tsdown's dependency rule as rolldown's `external` function: the package
/// build's [`oj_config::PackageExternals`], asked for the specifier as
/// written and again for the resolved path.
fn package_externals(externals: &oj_config::PackageExternals) -> rolldown::IsExternal {
    let externals = Arc::new(externals.clone());
    rolldown::IsExternal::Fn(Some(Arc::new(move |specifier, _importer, is_resolved| {
        let external = externals.is_external(specifier, is_resolved);
        Box::pin(async move { Ok(external) })
    })))
}

/// The npm package a module under `node_modules` belongs to
/// (`@scope/name` or `name`), from its path; None for the app's own module.
fn node_modules_package_of(id: &str) -> Option<String> {
    let id = id.replace('\\', "/");
    let at = id.rfind("/node_modules/")?;
    let rest = &id[at + "/node_modules/".len()..];
    let name = oj_config::package_name_of_specifier(rest);
    (!name.is_empty()).then(|| name.to_string())
}

/// tsdown's `copy`, after the bundle is written: a file goes to its
/// destination under the outDir the build wrote to (or the entry's `to`),
/// a directory with everything under it, a glob pattern each matching file
/// (flattened under the destination unless `flatten: false`).
fn copy_package_files(
    pkg: &oj_config::PackageBuild,
    out_dir: &Path,
    emitted: &mut Vec<(String, usize)>,
) -> anyhow::Result<()> {
    fn copy_one(from: &Path, to: &Path, emitted: &mut Vec<(String, usize)>) -> anyhow::Result<()> {
        if from.is_dir() {
            fs::create_dir_all(to)?;
            copy_public_dir(from, to)?;
            return Ok(());
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = fs::copy(from, to)
            .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
        emitted.push((
            to.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            bytes as usize,
        ));
        Ok(())
    }
    let root = &pkg.root;
    for entry in &pkg.copy {
        if entry.is_glob() {
            // The pattern is relative to the root, so the root itself is
            // escaped: a `[` or `*` in its path is a character, not a glob.
            let pattern = format!(
                "{}/{}",
                glob::Pattern::escape(&root.to_string_lossy()),
                entry.from
            );
            let mut any = false;
            for file in glob::glob(&pattern)
                .with_context(|| format!("package.copy: bad pattern {}", entry.from))?
            {
                let file = file.with_context(|| format!("package.copy: reading {}", entry.from))?;
                if !file.is_file() {
                    continue;
                }
                any = true;
                let rel = file.strip_prefix(root).unwrap_or(&file);
                let to = entry.destination(rel, root, out_dir);
                copy_one(&file, &to, emitted)?;
            }
            if !any {
                build_warning(format!(
                    "oj build (package): (!) copy: no file matches {}",
                    entry.from
                ));
            }
            continue;
        }
        let from = root.join(&entry.from);
        if !from.exists() {
            bail!("package.copy: {} does not exist", from.display());
        }
        let to = entry.destination(Path::new(&entry.from), root, out_dir);
        copy_one(&from, &to, emitted)?;
    }
    Ok(())
}

/// The library formats Vite accepts; `true` when the format needs `build.lib.name`.
fn lib_format(fmt: &str) -> Option<bool> {
    match fmt {
        "es" | "esm" | "cjs" => Some(false),
        "umd" | "iife" => Some(true),
        _ => None,
    }
}

/// Vite's `base`: `""` and `"./"` mean a relative base (URLs are emitted relative
/// to the page / stylesheet / chunk that references them, so the build can be
/// served from any path or from `file://`); anything else is an absolute prefix.
fn normalize_base(base: &str) -> String {
    if base.is_empty() || base == "./" {
        return "./".to_string();
    }
    // resolveBaseUrl: any other `.`-led value (`./sub/`, `../`) is invalid,
    // warned about and resolved to `/`.
    if base.starts_with('.') {
        build_warning(format!(
            "(!) invalid \"base\" option: {base}. The value can only be an absolute URL, \"./\", or an empty string."
        ));
        return "/".to_string();
    }
    let mut b = base.to_string();
    // Vite's resolveBaseUrl: an external URL (`https://cdn.example.com/`,
    // `//cdn/`) is kept as written in a build; anything else is a path.
    let external = b.starts_with("//")
        || b.find("://")
            .is_some_and(|at| at > 0 && b[..at].chars().all(|c| c.is_ascii_alphabetic()));
    if !external {
        // `new URL(base, "http://vite.dev").pathname`: dot segments resolved
        // and the path percent-encoded as a URL parser writes it.
        b = url_pathname(&b);
    }
    if !b.starts_with('/') && !external {
        b.insert(0, '/');
    }
    if !b.ends_with('/') {
        b.push('/');
    }
    b
}

/// The `pathname` the WHATWG URL parser gives a path (`new URL(path,
/// "http://vite.dev")`): a query or fragment cut off, `.` and `..` segments
/// resolved (`..` past the root is dropped, one at the end keeps the
/// trailing slash), and the path percent-encode set encoded: a space, `"`,
/// `<`, `>`, `` ` ``, `{`, `}`, control characters and every non-ASCII
/// byte. A `%` stays, as the parser keeps whatever it reads as encoded.
fn url_pathname(path: &str) -> String {
    let path = &path[..path.find(['?', '#']).unwrap_or(path.len())];
    // A relative path resolves against the base URL's root.
    let path = path.strip_prefix('/').unwrap_or(path);
    let encode = |segment: &str| -> String {
        let mut out = String::with_capacity(segment.len());
        for byte in segment.bytes() {
            if byte <= 0x20
                || byte >= 0x7f
                || matches!(byte, b'"' | b'<' | b'>' | b'`' | b'{' | b'}')
            {
                out.push_str(&format!("%{byte:02X}"));
            } else {
                out.push(byte as char);
            }
        }
        out
    };
    let mut segments: Vec<String> = Vec::new();
    let mut parts = path.split('/').peekable();
    let mut trailing_slash = false;
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        match part {
            "." => trailing_slash = last,
            ".." => {
                segments.pop();
                trailing_slash = last;
            }
            other => {
                segments.push(encode(other));
                trailing_slash = false;
            }
        }
    }
    let mut out = format!("/{}", segments.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Vite's `decodedBase`: the resolved base percent-decoded (`decodeURI`),
/// which every URL the build joins (in JS, CSS and HTML) is built on, while
/// `import.meta.env.BASE_URL` and the plugins' `config.base` keep the
/// encoded value; a base that does not decode is refused with Vite's message.
fn decoded_base(base: &str) -> anyhow::Result<String> {
    let normalized = normalize_base(base);
    decode_uri(&normalized).ok_or_else(|| {
        anyhow::anyhow!(
            "The value passed to \"base\" option was malformed. It should be a valid URL."
        )
    })
}

/// `import.meta.env.BASE_URL` as Vite defines it: its resolved base, which
/// keeps the trailing slash only when the config wrote one (`/app` stays
/// `/app`; the URLs oj joins take [`normalize_base`]'s), `./` for a
/// relative base, an external URL as written.
fn vite_base_url(base: &str) -> String {
    let normalized = normalize_base(base);
    if normalized == "./" || normalized == "/" || base.ends_with('/') {
        return normalized;
    }
    normalized.trim_end_matches('/').to_string()
}

/// [`vite_base_url`] for an SSR build: Vite resolves the relative-base
/// shortcut (`""`, `"./"`) to `/` when `build.ssr` is set (config.ts
/// resolveBaseUrl: `!isBuild || isSsrBuild ? "/" : "./"`).
fn vite_ssr_base_url(base: &str) -> String {
    if base.is_empty() || base == "./" {
        return "/".to_string();
    }
    vite_base_url(base)
}

pub(crate) fn is_relative_base(base: &str) -> bool {
    base == "./"
}

/// A public URL for an output file from a root-level page (or any consumer that
/// sits at the outDir root).
fn with_base(filename: &str, base: &str) -> String {
    format!("{base}{}", filename.trim_start_matches('/'))
}

/// The base to use from a page at `out_rel` (e.g. `nested/index.html`): with a
/// relative base that is `../` per directory level, otherwise the absolute base.
fn page_base(base: &str, out_rel: &str) -> String {
    if !is_relative_base(base) {
        return base.to_string();
    }
    let depth = out_rel.trim_start_matches('/').matches('/').count();
    if depth == 0 {
        "./".to_string()
    } else {
        "../".repeat(depth)
    }
}

/// URL for an emitted asset as referenced from an emitted stylesheet: relative
/// bases become a path relative to where the stylesheets land (the
/// `assetFileNames` directory, `assets/` by default), absolute bases the public path.
fn css_asset_url(name: &str, base: &str, asset_names: Option<&str>) -> String {
    if is_relative_base(base) {
        css_relative_url(name, asset_names)
    } else {
        with_base(name, base)
    }
}

/// An emitted asset's path from where the stylesheets land (css-post's
/// `toRelative`: from the `assetFileNames` directory, `assets/` by default).
fn css_relative_url(name: &str, asset_names: Option<&str>) -> String {
    let css_file = render_asset_name(asset_names, "style", "00000000", "css");
    relative_chunk_path(&css_file, name)
}

/// A sheet's `url()` as `experimental.renderBuiltUrl` may decide it (css-post's
/// toOutputFilePathInCss, build-html's toOutputFilePathInHtml for a page's
/// inline CSS), given the URL under the base alone (`plain`) and the two
/// the function picks between: from the host (`relative`) and under the
/// base (`under_base`). Without a host to ask, `plain`.
fn css_built_url(
    opts: CssAssetOpts<'_>,
    filename: &str,
    kind: UrlKind,
    plain: impl FnOnce() -> String,
    relative: impl FnOnce() -> String,
    under_base: impl FnOnce() -> String,
) -> String {
    match (opts.urls, opts.host) {
        (Some(urls), Some(host)) => urls.as_text(filename, kind, host, relative, under_base),
        _ => plain(),
    }
}

/// `to` relative to the directory of `from` (both outDir-relative, `/`-separated).
fn relative_chunk_path(from: &str, to: &str) -> String {
    let from_dir: Vec<&str> = from
        .rsplit_once('/')
        .map(|(d, _)| d.split('/').collect())
        .unwrap_or_default();
    let to_parts: Vec<&str> = to.split('/').collect();
    let common = from_dir
        .iter()
        .zip(to_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = String::new();
    for _ in common..from_dir.len() {
        out.push_str("../");
    }
    if out.is_empty() {
        out.push_str("./");
    }
    out.push_str(&to_parts[common..].join("/"));
    out
}

/// All chunks reachable from `entry` via static imports (excludes `entry`),
/// as `map` names them.
fn transitive_imports<'m>(
    entry: &str,
    map: &'m std::collections::HashMap<String, Vec<String>>,
) -> std::collections::BTreeSet<&'m str> {
    let mut seen = std::collections::BTreeSet::new();
    let mut stack: Vec<&str> = map
        .get(entry)
        .map(|deps| deps.iter().map(String::as_str).collect())
        .unwrap_or_default();
    while let Some(f) = stack.pop() {
        if seen.insert(f) {
            if let Some(deps) = map.get(f) {
                stack.extend(deps.iter().map(String::as_str));
            }
        }
    }
    seen
}

/// The synchronous chunks of the pages rooted at `entries`, dependency-first:
/// each chunk's static imports (recursively) precede the chunk itself. This is
/// the order `vite build` links a page's stylesheets in, so a module stylesheet
/// can override a vendor one at equal specificity. A chunk reachable from more
/// than one entry is emitted once, even if the imports form a cycle.
pub(crate) fn ordered_sync_chunks(
    entries: &[String],
    map: &std::collections::HashMap<String, Vec<String>>,
) -> Vec<String> {
    sync_chunks_in_order(entries, map)
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// [`ordered_sync_chunks`] as the names `entries` and `map` hold.
fn sync_chunks_in_order<'m>(
    entries: &'m [impl AsRef<str>],
    map: &'m std::collections::HashMap<String, Vec<String>>,
) -> Vec<&'m str> {
    fn visit<'m>(
        f: &'m str,
        map: &'m std::collections::HashMap<String, Vec<String>>,
        seen: &mut std::collections::HashSet<&'m str>,
        out: &mut Vec<&'m str>,
    ) {
        if !seen.insert(f) {
            return;
        }
        for dep in map.get(f).into_iter().flatten() {
            visit(dep, map, seen, out);
        }
        out.push(f); // dependencies before the chunk itself
    }

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for e in entries {
        visit(e.as_ref(), map, &mut seen, &mut out);
    }
    out
}

/// `@stylexjs/unplugin`'s generateBundle: its sheet appended to a stylesheet
/// the build emits, before that file is hashed.
/// A chunk's module stylesheets as the CSS asset Vite writes: concatenated,
/// then finished as one sheet ([`oj_css::finalize_chunk_css`]).
fn chunk_css_asset(css: &str, resolve: &oj_css::CssResolve<'_>) -> anyhow::Result<String> {
    oj_css::finalize_chunk_css(css, resolve).map_err(|e| anyhow::anyhow!(e))
}

fn append_stylex(mut css: String, stylex: Option<&str>) -> String {
    let Some(sheet) = stylex else {
        return css;
    };
    if css.is_empty() {
        css.push_str(sheet);
    } else {
        css.reserve(1 + sheet.len());
        css.push('\n');
        css.push_str(sheet);
    }
    css
}

/// The plugin's writeBundle fallback for a build with no stylesheet:
/// `assets/stylex.css` in the output, linked from nowhere.
fn write_stylex_fallback(
    out_dir: &Path,
    stylex: Option<String>,
    emitted: &mut Vec<(String, usize)>,
) -> anyhow::Result<()> {
    let Some(sheet) = stylex else {
        return Ok(());
    };
    fs::create_dir_all(out_dir.join("assets"))?;
    fs::write(out_dir.join("assets/stylex.css"), &sheet)?;
    emitted.push(("assets/stylex.css".to_string(), sheet.len()));
    Ok(())
}

/// The `[name]` of a chunk's stylesheet, as Vite's css-post names it (see
/// `chunk_sheet_stem`): the entry's basename, else the chunk name with its
/// extension replaced.
fn chunk_sheet_stem_of(chunk_name: &str, is_entry: bool, facade: Option<&str>) -> String {
    let facade_is_css =
        facade.is_some_and(|f| is_stylesheet_path(f.split(['?', '#']).next().unwrap_or("")));
    crate::start_bundle::assets::chunk_sheet_stem(chunk_name, is_entry, facade_is_css)
}

/// An asset's `[name]`, as rolldown's default `sanitizeFileName` makes it
/// (`/` and `\\` are not part of a base name): control characters and the
/// characters a URL or a shell would read are `_`; a space or a non-ASCII
/// letter stands, and the URL encodes it.
fn sanitize_asset_name(s: &str) -> String {
    crate::start_bundle::assets::sanitize_file_name(&s.replace(['/', '\\'], "_"))
}

/// The hash rolldown names an emitted asset by, which Vite's assets carry:
/// xxh3-128 of the bytes in rolldown's url-safe base64 (21 characters; a
/// file name takes the first 8, or `[hash:N]`'s N).
pub(crate) fn content_hash(bytes: &[u8]) -> String {
    rolldown_utils::xxhash::xxhash_with_base(bytes, 64)
}

/// A stylesheet asset's hash: Vite's finalizeCss emits the sheet with
/// `/*$vite$:1*/` appended (vitejs/vite#18038, so a sheet's name moved when
/// its links gained `crossorigin`) and strips it in generateBundle, so the
/// name hashes the marker the file no longer has.
pub(crate) fn css_asset_hash(css: &str) -> String {
    content_hash(vite_marked_css(css.to_string()).as_bytes())
}

/// Emit a CSS-referenced asset (font/image) under a content hash and return its
/// base-prefixed URL, or None to leave the `url()` untouched (data:/absolute/external).
/// How files oj writes itself (CSS url() assets, chunk stylesheets) are named
/// and when they are inlined: `build.assetsInlineLimit` and
/// `build.rollupOptions.output.assetFileNames`.
#[derive(Clone, Copy)]
struct CssAssetOpts<'a> {
    inline_limit: u64,
    asset_names: Option<&'a str>,
    /// Alias and root-absolute resolution for `url()` specifiers.
    resolve: oj_css::CssResolve<'a>,
    /// The assets rolldown emitted, by content hash: a `url()` asset of the
    /// same bytes is that file, under its name (rolldown dedups emitted
    /// assets by source hash, the first name standing).
    known_assets: Option<&'a std::collections::HashMap<String, String>>,
    /// The base a `url()` is written under instead of the sheet's own: a
    /// page's inline CSS takes the page's (`./`, `../` or the absolute base).
    url_base: Option<&'a str>,
    /// How the sheet's URLs are written when `experimental.renderBuiltUrl`
    /// may decide (see [`BuiltUrls::as_text`]); None writes them under the
    /// base alone.
    urls: Option<&'a BuiltUrls>,
    /// The sheet as the function's host: a chunk's or `?url` sheet by Vite's
    /// `cssAssetName` (set by [`chunk_stylesheet`]), a page's inline CSS by
    /// the page.
    host: Option<UrlHost<'a>>,
    /// Emits a `url()` file through the bundler instead of writing it
    /// (an `?inline` sheet's, resolved when its chunk renders): the file,
    /// its bytes and the postfix its url carries, to the marker text that
    /// stands for its URL. None writes the file under `asset_names`.
    emitter: Option<CssUrlEmitter<'a>>,
}

/// See [`CssAssetOpts::emitter`]: (the file, its bytes, its url's postfix)
/// to the marker standing for its URL.
type CssUrlEmitter<'a> = &'a dyn Fn(&Path, &[u8], &str) -> Option<String>;

impl std::fmt::Debug for CssAssetOpts<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CssAssetOpts")
            .field("inline_limit", &self.inline_limit)
            .field("asset_names", &self.asset_names)
            .field("known_assets", &self.known_assets)
            .field("url_base", &self.url_base)
            .field("emitter", &self.emitter.is_some())
            .finish_non_exhaustive()
    }
}

/// Render Vite/rolldown `assetFileNames` placeholders (`[name]`, `[hash]`,
/// `[ext]`, `[extname]`); the default is Vite's `assets/[name]-[hash][extname]`.
pub(crate) fn render_asset_name(
    pattern: Option<&str>,
    name: &str,
    hash: &str,
    ext: &str,
) -> String {
    let pattern = pattern.unwrap_or("assets/[name]-[hash][extname]");
    let extname = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    let mut out = pattern
        .replace("[name]", name)
        .replace("[extname]", &extname)
        .replace("[ext]", ext);
    // `[hash]` is 8 characters, `[hash:N]` N of them (1 to 21), as rolldown
    // renders a file name.
    while let Some(start) = out.find("[hash") {
        let Some(len) = out[start..].find(']') else {
            break;
        };
        let spec = &out[start + "[hash".len()..start + len];
        let n = match spec.strip_prefix(':') {
            Some(n) => n.parse::<usize>().unwrap_or(8).clamp(1, 21),
            None if spec.is_empty() => 8,
            None => break,
        };
        out.replace_range(start..=start + len, &hash[..hash.len().min(n)]);
    }
    out
}

/// Vite's CSS url resolver with vite:asset's `fileToUrl` (css.ts
/// `urlResolver`, asset.ts `resolveBuiltAsset` / `shouldInline`): the url
/// is percent-decoded where it decodes (a `%` that is no escape stays, as
/// browsers read it); a public-dir file keeps its path, with its query,
/// under the base (relative to the sheet's directory under a relative
/// base); any other file is read, inlined as a data URL when `?inline` says
/// so, or when it is under `assetsInlineLimit`, not `?no-inline`, not
/// `.html` and not an `.svg` addressed by fragment (a non-svg fragment
/// inlines, the fragment dropped), else emitted under its content hash,
/// its query (minus `no-inline`) and fragment following the file name. The
/// url is `encodeURIPath`'d. `seen` maps each emitted source to its file.
/// None leaves the `url()` as written (data:, external, `#fragment`, a
/// missing file).
fn emit_css_url(
    inner: &str,
    css_dir: &Path,
    out_dir: &Path,
    base: &str,
    opts: CssAssetOpts<'_>,
    emitted: &mut Vec<(String, usize)>,
    seen: &mut std::collections::HashMap<PathBuf, String>,
) -> Option<String> {
    let decoded = decode_uri(inner).unwrap_or_else(|| inner.to_string());
    let url = decoded.as_str();
    if url.is_empty()
        || url.starts_with("data:")
        || url.starts_with("//")
        || url.starts_with('#')
        || url
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme.chars().all(|c| c.is_ascii_lowercase()))
    {
        return None;
    }
    let postfix_at = url.find(['?', '#']).unwrap_or(url.len());
    let (clean, postfix) = url.split_at(postfix_at);
    // A public-dir file: its url under the base, as `publicFileToBuiltUrl`
    // and the renderChunk rewrite leave it (`/base/icon.png?v=1`; from the
    // sheet's directory under a relative base: `../icon.png`).
    if let Some(rest) = clean.strip_prefix('/') {
        if !rest.is_empty() && opts.resolve.public_file(clean).is_some() {
            // An `?inline` sheet's url resolves when its chunk renders, as
            // its emitted files do (css-post's publicFileToBuiltUrl marker,
            // rendered by renderAssetUrlInJS with the chunk as the host).
            if opts.emitter.is_some() {
                return Some(public_asset_placeholder(&format!("{rest}{postfix}")));
            }
            // The function sees the path without its slash, as Vite's
            // `publicUrl.slice(1)`, and picks between the url from the host
            // and the one under the base.
            let public = css_built_url(
                opts,
                rest,
                UrlKind::Public,
                || match opts.url_base {
                    Some(url_base) => with_base(clean, url_base),
                    None if is_relative_base(base) => css_asset_url(rest, base, opts.asset_names),
                    None => with_base(clean, base),
                },
                || match opts.url_base {
                    Some(url_base) => with_base(clean, url_base),
                    None => css_relative_url(rest, opts.asset_names),
                },
                || with_base(clean, opts.urls.map_or(base, BuiltUrls::base)),
            );
            return Some(encode_uri_path(&format!("{public}{postfix}")));
        }
    }
    // `[id, fragment] = url.split('#')`: the fragment rides along; the id's
    // query decides inlining (`?inline`, `?no-inline`) and follows the file.
    let (id, fragment) = match url.split_once('#') {
        Some((id, rest)) => (id, rest.split('#').next().filter(|f| !f.is_empty())),
        None => (url, None),
    };
    // The query keeps its `?` even when empty (`font.woff2?#iefix`), as
    // Vite's splitFileAndPostfix keeps the postfix as written.
    let (file_spec, query) = match id.split_once('?') {
        Some((file, query)) => (file, format!("?{query}")),
        None => (id, String::new()),
    };
    // An alias or a root-absolute path names a file that is emitted like a
    // relative one.
    let abs = if let Some(aliased) = opts.resolve.alias_path(file_spec) {
        aliased
    } else if file_spec.starts_with('/') {
        opts.resolve.root_path(file_spec)?
    } else {
        css_dir.join(file_spec)
    };
    let abs = abs.canonicalize().ok()?;
    let data = std::fs::read(&abs).ok()?;
    let ext = abs.extension().and_then(|s| s.to_str()).unwrap_or("");
    let inline = if oj_server::has_word_param(&query, "no-inline") {
        false
    } else if oj_server::has_word_param(&query, "inline") {
        true
    } else if ext.eq_ignore_ascii_case("html")
        || (ext.eq_ignore_ascii_case("svg") && fragment.is_some())
    {
        // Never a page, never an svg addressed by fragment (its `#id`).
        false
    } else {
        (data.len() as u64) < opts.inline_limit
    };
    if inline {
        if ext.eq_ignore_ascii_case("svg") {
            return Some(svg_data_url(&String::from_utf8_lossy(&data)));
        }
        return Some(format!("data:{};base64,{}", asset_mime(ext), b64(&data)));
    }
    if let Some(emit) = opts.emitter {
        // Vite's urlResolver: the asset's marker, the fragment after it.
        let marker = emit(&abs, &data, &strip_no_inline_query(&query))?;
        return Some(match fragment {
            Some(fragment) => format!("{marker}#{fragment}"),
            None => marker,
        });
    }
    let name = match seen.get(&abs) {
        Some(file) => file.clone(),
        None => {
            let hash = content_hash(&data);
            let stem = abs.file_stem().and_then(|s| s.to_str()).unwrap_or("asset");
            let name = match opts.known_assets.and_then(|known| known.get(&hash)) {
                // The bytes are an asset rolldown emitted: that file, by its name.
                Some(file) => file.clone(),
                None => {
                    let name =
                        render_asset_name(opts.asset_names, &sanitize_asset_name(stem), &hash, ext);
                    let dest = out_dir.join(&name);
                    if let Some(p) = dest.parent() {
                        let _ = std::fs::create_dir_all(p);
                    }
                    std::fs::write(&dest, &data).ok()?;
                    emitted.push((name.clone(), data.len()));
                    name
                }
            };
            seen.insert(abs, name.clone());
            name
        }
    };
    let mut postfix = strip_no_inline_query(&query);
    if let Some(fragment) = fragment {
        postfix.push('#');
        postfix.push_str(fragment);
    }
    let url = css_built_url(
        opts,
        &name,
        UrlKind::Asset,
        || match opts.url_base {
            Some(url_base) => with_base(&name, url_base),
            None => css_asset_url(&name, base, opts.asset_names),
        },
        || match opts.url_base {
            Some(url_base) => with_base(&name, url_base),
            None => css_relative_url(&name, opts.asset_names),
        },
        || with_base(&name, opts.urls.map_or(base, BuiltUrls::base)),
    );
    Some(encode_uri_path(&format!("{url}{postfix}")))
}

/// JavaScript's `decodeURI`, or None where it throws (a `%` that starts no
/// escape, an escape that is no UTF-8): each `%XX` run decoded, except the
/// escapes of the reserved characters (`;/?:@&=+$,#`), which stay encoded.
fn decode_uri(input: &str) -> Option<String> {
    if !input.contains('%') {
        return Some(input.to_string());
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            let c = input[i..].chars().next()?;
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        // A run of escapes: the bytes of one or more characters.
        let start = i;
        let mut decoded: Vec<u8> = Vec::new();
        while i < bytes.len() && bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        }
        let text = std::str::from_utf8(&decoded).ok()?;
        let mut at = start;
        for c in text.chars() {
            let escaped = &input[at..at + 3 * c.len_utf8()];
            if ";/?:@&=+$,#".contains(c) {
                out.push_str(escaped);
            } else {
                out.push(c);
            }
            at += 3 * c.len_utf8();
        }
    }
    Some(out)
}

/// vite:asset's postfix for an emitted asset: `?query`, minus a `no-inline`
/// param (`postfix.replace(noInlineRE, '').replace(/^&/, '?')`).
fn strip_no_inline_query(query: &str) -> String {
    let Some(at) = query.find("no-inline").filter(|&at| {
        at > 0
            && matches!(query.as_bytes()[at - 1], b'?' | b'&')
            && !query[at + "no-inline".len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    }) else {
        return query.to_string();
    };
    let mut out = format!("{}{}", &query[..at - 1], &query[at + "no-inline".len()..]);
    if out.starts_with('&') {
        out.replace_range(..1, "?");
    }
    out
}

/// Rewrite relative `url()` refs in one stylesheet to point at emitted,
/// content-hashed assets, since the stylesheet is concatenated into
/// `/assets/style-*.css` where the original relative paths would 404.
fn rebase_css_urls<'c>(
    css: &'c str,
    css_dir: &Path,
    out_dir: &Path,
    base: &str,
    opts: CssAssetOpts<'_>,
    emitted: &mut Vec<(String, usize)>,
    seen: &mut std::collections::HashMap<PathBuf, String>,
) -> Cow<'c, str> {
    if !css.contains("url(") && !css.contains("image-set(") {
        return Cow::Borrowed(css);
    }
    // Vite's url rewrite: `url()` (not an `@import`'s, not `xurl(`) and
    // `image-set()` candidates (lightningcss prints one as a bare string),
    // each keeping its quoting, a bare url quoted only where the new one
    // needs it (doUrlReplace).
    let state = std::cell::RefCell::new((emitted, seen));
    Cow::Owned(oj_css::rewrite_css_asset_urls(css, &|url: &str| {
        let mut state = state.borrow_mut();
        let (emitted, seen) = &mut *state;
        emit_css_url(url, css_dir, out_dir, base, opts, emitted, seen)
    }))
}

/// Vite's css-post generateBundle for the pure CSS chunks: a chunk of
/// nothing but stylesheets (no exports, every module a sheet, not an entry)
/// leaves the output and the disk; the chunks that imported it lose the
/// import (the statement becomes a `/* empty css */` comment of its length,
/// so their maps hold) and take over its sheets, in their `css` and their
/// manifest rows; a dynamic import of it answers with its sheets alone (see
/// [`apply_preload_helper`]). Returns the dropped chunks' files with their
/// sheets, as Vite's removedPureCssFilesCache records them.
/// A module id without its query and fragment.
fn unqueried(m: &str) -> &str {
    m.split(['?', '#']).next().unwrap_or(m)
}

#[allow(clippy::too_many_arguments)]
fn drop_pure_css_chunks(
    output: &mut rolldown::BundleOutput,
    out_dir: &Path,
    root: &Path,
    css_sources: &std::collections::HashSet<String>,
    css_split: bool,
    imports_map: &mut std::collections::HashMap<String, Vec<String>>,
    chunk_css: &mut Vec<(String, String)>,
    chunk_css_assets: &mut Vec<(String, Vec<String>)>,
    manifest_entries: &mut Vec<ManifestEntry>,
    manifest_assets: &mut Vec<ManifestAsset>,
) -> anyhow::Result<std::collections::HashMap<String, Vec<String>>> {
    use rolldown_common::Output;
    // css-post's renderChunk: a chunk with no exports whose every module is
    // a compiled sheet (not a CSS module, whose class map is JS; not a
    // `?transform-only` copy, which a `?url` import holds), or whose JS
    // rendered to nothing (a non-entry of side-effect imports alone), at
    // least one module a sheet. Split or not: a pure chunk leaves the
    // bundle either way (css-post adds it before the `cssCodeSplit`
    // branch), and in no-split mode a CSS entry is an error.
    let has_css = |m: &str| !m.contains("transform-only") && css_sources.contains(m);
    let pure: Vec<(String, Option<String>, bool)> = output
        .assets
        .iter()
        .filter_map(|out| match out {
            Output::Chunk(c)
                if c.exports.is_empty()
                    && c.modules.keys.iter().any(|m| has_css(m.as_ref()))
                    && !c
                        .modules
                        .keys
                        .iter()
                        .any(|m| oj_css::is_css_module(unqueried(m.as_ref())))
                    && ((c.code.is_empty() && !c.is_entry)
                        || c.modules.keys.iter().all(|m| has_css(m.as_ref()))) =>
            {
                Some((
                    c.filename.to_string(),
                    c.facade_module_id.as_ref().map(|f| f.to_string()),
                    c.is_entry,
                ))
            }
            _ => None,
        })
        .collect();
    let mut removed: std::collections::HashMap<String, Vec<String>> = Default::default();
    if pure.is_empty() {
        return Ok(removed);
    }
    if !css_split {
        if let Some((_, facade, _)) = pure.iter().find(|(_, _, is_entry)| *is_entry) {
            let shown = facade.clone().unwrap_or_default();
            bail!(
                "When \"build.cssCodeSplit: false\" is set, CSS files cannot be used as entry points (found \"{shown}\")."
            );
        }
    }
    let facades: std::collections::HashMap<String, Option<String>> = pure
        .iter()
        .map(|(file, facade, _)| (file.clone(), facade.clone()))
        .collect();
    // The CSS entries among them, in bundle order: chunk file -> chunk name.
    let css_entries: Vec<(String, String)> = output
        .assets
        .iter()
        .filter_map(|out| match out {
            Output::Chunk(c) if pure.iter().any(|(f, _, e)| *e && f == c.filename.as_str()) => {
                Some((c.filename.to_string(), c.name.to_string()))
            }
            _ => None,
        })
        .collect();
    let pure: std::collections::HashSet<String> = pure.into_iter().map(|(file, ..)| file).collect();
    for file in &pure {
        let sheets: Vec<String> = chunk_css
            .iter()
            .filter(|(chunk, _)| chunk == file)
            .map(|(_, css)| css.clone())
            .collect();
        removed.insert(file.clone(), sheets);
    }
    for out in output.assets.iter_mut() {
        let Output::Chunk(chunk) = out else { continue };
        let imported: Vec<String> = chunk
            .imports
            .iter()
            .filter(|i| pure.contains(i.as_str()))
            .map(|i| i.to_string())
            .collect();
        if imported.is_empty() {
            continue;
        }
        let chunk = Arc::make_mut(chunk);
        chunk.code = blank_pure_css_imports(&chunk.code, chunk.filename.as_str(), &imported);
        chunk.imports.retain(|i| !pure.contains(i.as_str()));
        fs::write(out_dir.join(chunk.filename.as_str()), &chunk.code)?;
        let file = chunk.filename.to_string();
        if let Some(list) = imports_map.get_mut(&file) {
            list.retain(|i| !pure.contains(i));
        }
        for taken in &imported {
            for css in removed.get(taken).into_iter().flatten() {
                if !chunk_css.iter().any(|(c, s)| *c == file && s == css) {
                    chunk_css.push((file.clone(), css.clone()));
                }
                if let Some(entry) = manifest_entries.iter_mut().find(|e| e.file == file) {
                    if !entry.css.contains(css) {
                        entry.css.push(css.clone());
                    }
                }
            }
            // css-post's generateBundle moves the dropped chunk's
            // `importedAssets` (its sheets' url() files) to the importer
            // along with its `importedCss`, so the manifest row lists them.
            let taken_assets: Vec<String> = chunk_css_assets
                .iter()
                .filter(|(c, _)| c == taken)
                .flat_map(|(_, a)| a.iter().cloned())
                .collect();
            if !taken_assets.is_empty() {
                match chunk_css_assets.iter_mut().find(|(c, _)| *c == file) {
                    Some((_, assets)) => {
                        for asset in taken_assets {
                            if !assets.contains(&asset) {
                                assets.push(asset);
                            }
                        }
                    }
                    None => chunk_css_assets.push((file.clone(), taken_assets)),
                }
            }
        }
    }
    for file in &pure {
        let _ = fs::remove_file(out_dir.join(file));
        let _ = fs::remove_file(out_dir.join(format!("{file}.map")));
        imports_map.remove(file);
    }
    // The chunk and its sourcemap leave the bundle (css-post deletes both).
    output.assets.retain(|out| match out {
        Output::Chunk(c) => !pure.contains(c.filename.as_str()),
        Output::Asset(a) => !a
            .filename
            .strip_suffix(".map")
            .is_some_and(|chunk| pure.contains(chunk)),
    });
    chunk_css.retain(|(chunk, _)| !pure.contains(chunk));
    // The dropped chunk's row goes with it; its sheet, emitted under the
    // chunk's original file name (its facade), keeps a row of its own keyed
    // by that name, as rolldown's manifest keys an asset no chunk row names
    // (a facade-less chunk's sheet has its `_<sheet>` row already). A CSS
    // entry's sheet is the entry now: its row carries the chunk's name, the
    // asset's names and `isEntry` (rolldown's manifest `create_asset` for
    // Vite's cssEntriesMap).
    manifest_entries.retain(|e| !pure.contains(&e.file));
    for (file, sheets) in &removed {
        let Some(key) = facades
            .get(file)
            .and_then(|facade| chunk_source_key(facade.as_deref(), root))
        else {
            continue;
        };
        for sheet in sheets {
            if !manifest_entries.iter().any(|e| e.key == key)
                && !manifest_assets.iter().any(|r| r.key == key)
            {
                let is_css_entry = css_entries.iter().any(|(f, _)| f == file);
                if !is_css_entry {
                    manifest_assets.push(ManifestAsset::plain(key.clone(), sheet.clone()));
                    continue;
                }
                // Every CSS entry whose sheet is this file (one asset, deduped
                // by content): rolldown's manifest makes one row for it, named
                // by the last entry registered (Vite's cssEntriesMap), its
                // `names` every asset name, its `src` the first original file
                // name, and keys it under each.
                let sheet_asset_name = |chunk_file: &str, name: &str| {
                    let facade_is_css = facades
                        .get(chunk_file)
                        .and_then(|f| f.as_deref())
                        .is_some_and(|f| is_stylesheet_path(unqueried(f)));
                    format!(
                        "{}.css",
                        crate::start_bundle::assets::chunk_sheet_stem(name, true, facade_is_css)
                    )
                };
                let owners: Vec<(&String, &String)> = css_entries
                    .iter()
                    .filter(|(f, _)| removed.get(f).is_some_and(|sheets| sheets.contains(sheet)))
                    .map(|(f, name)| (f, name))
                    .collect();
                let mut names: Vec<String> = owners
                    .iter()
                    .map(|(f, name)| sheet_asset_name(f, name))
                    .collect();
                names.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
                names.dedup();
                let mut sources: Vec<String> = owners
                    .iter()
                    .filter_map(|(f, _)| {
                        facades
                            .get(*f)
                            .and_then(|facade| chunk_source_key(facade.as_deref(), root))
                    })
                    .collect();
                sources.sort();
                // The files the sheet names by url(): css-post sets the
                // sheet's `importedAssets` to each owning entry chunk's in
                // turn, when it has any (one sheet, so every owner names the
                // same files).
                let assets: Vec<String> = owners
                    .iter()
                    .rev()
                    .find_map(|(f, _)| {
                        chunk_css_assets
                            .iter()
                            .find(|(chunk, assets)| chunk == *f && !assets.is_empty())
                            .map(|(_, assets)| assets.clone())
                    })
                    .unwrap_or_default();
                manifest_assets.push(ManifestAsset {
                    key: key.clone(),
                    file: sheet.clone(),
                    is_entry: true,
                    name: owners.last().map(|(_, name)| (*name).clone()),
                    names,
                    src: sources.first().filter(|s| **s != key).cloned(),
                    assets,
                });
            }
        }
    }
    Ok(removed)
}

/// Vite's getEmptyChunkReplacer for es output: each `import "<chunk>";` of
/// a dropped pure CSS chunk, by its path relative to the importing chunk
/// (with or without `./`), becomes `/* empty css ... */` of the same length.
fn blank_pure_css_imports(code: &str, chunk_file: &str, pure: &[String]) -> String {
    let mut out = code.to_string();
    for file in pure {
        let rel = relative_to_chunk(chunk_file, file);
        let mut specs = vec![rel.clone()];
        if !rel.starts_with("../") {
            specs.push(format!("./{rel}"));
        }
        for spec in specs {
            for quote in ['"', '\''] {
                // Vite's getEmptyChunkReplacer: `\bimport\s*["']spec["'];`.
                let tail = format!("{quote}{spec}{quote};");
                let mut from = 0;
                while let Some(found) = out[from..].find("import") {
                    let at = from + found;
                    from = at + "import".len();
                    let word_before = out[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$');
                    if word_before {
                        continue;
                    }
                    let rest = &out[from..];
                    let gap = rest.len() - rest.trim_start().len();
                    if !rest[gap..].starts_with(&tail) {
                        continue;
                    }
                    let end = from + gap + tail.len();
                    let comment = format!(
                        "/* empty css {}*/",
                        " ".repeat((end - at).saturating_sub(15))
                    );
                    out.replace_range(at..end, &comment);
                    from = at + comment.len();
                }
            }
        }
    }
    out
}

/// `build.cssCodeSplit`: emit one stylesheet per chunk that imports CSS and
/// return `(chunk filename, css filename)` pairs. Which pages link which
/// stylesheet render-blocking is decided per page by `page_css_files`; chunks
/// only reached through dynamic imports get their CSS from `__vitePreload` (and
/// a self-injecting fallback, see `apply_preload_helper`).
#[allow(clippy::too_many_arguments)]
fn emit_split_css_files(
    output: &rolldown::BundleOutput,
    collected_css: &CollectedCss,
    out_dir: &Path,
    root: &Path,
    base: &str,
    opts: CssAssetOpts<'_>,
    registry: &SharedSheetRegistry,
    rolldown_files: &std::collections::HashSet<String>,
    emitted: &mut Vec<(String, usize)>,
    manifest_entries: &mut [ManifestEntry],
    manifest_assets: &mut Vec<ManifestAsset>,
    stylex_css: &mut Option<String>,
    chunk_css_assets: &mut Vec<(String, Vec<String>)>,
) -> anyhow::Result<Vec<(String, String)>> {
    // The build is over: the sheets are read in place for the whole pass.
    let collected = collected_css.lock().unwrap();
    let css_map: std::collections::HashMap<&str, &str> = collected
        .iter()
        .map(|(id, css)| (id.as_ref(), css.as_ref()))
        .collect();
    let mut chunk_css: Vec<(String, String)> = Vec::new();
    if css_map.is_empty() {
        return Ok(chunk_css);
    }
    let mut seen_assets: std::collections::HashMap<PathBuf, String> =
        std::collections::HashMap::new();
    // The sources `seen_assets` held before the chunk at hand: the chunk's
    // own url() files are the rest.
    let mut seen_before: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut sheets: Vec<(&rolldown_common::OutputChunk, ChunkStylesheet)> = Vec::new();
    for asset in &output.assets {
        let rolldown_common::Output::Chunk(chunk) = asset else {
            continue;
        };
        let emitted_before = emitted.len();
        for source in seen_assets.keys() {
            if !seen_before.contains(source) {
                seen_before.insert(source.clone());
            }
        }
        let Some(mut sheet) = chunk_stylesheet(
            &chunk_sheet_stem_of(
                &chunk.name,
                chunk.is_entry,
                chunk.facade_module_id.as_deref(),
            ),
            chunk.modules.keys.iter().map(|m| -> &str { m.as_ref() }),
            &css_map,
            root,
            out_dir,
            base,
            opts,
            emitted,
            &mut seen_assets,
        )?
        else {
            continue;
        };
        // css-post emits the sheet `if (chunkCSS || isEntry)`: one that
        // finished empty only for a CSS entry (whose JS placeholder goes,
        // see `drop_pure_css_chunks`; Vite keeps the `.css` input's asset).
        let facade_is_css = chunk
            .facade_module_id
            .as_deref()
            .is_some_and(|f| is_stylesheet_path(unqueried(f)));
        if sheet.css.is_empty() && !(chunk.is_entry && facade_is_css) {
            continue;
        }
        // The name the build gave these bytes (renderChunk registered the
        // chunks' sheets in order): a sheet another holds is that file.
        sheet.name = registry
            .lock()
            .unwrap()
            .name_for(&css_asset_hash(&sheet.css), sheet.name.clone());
        // The files the sheet's url()s emitted: the chunk's assets, as
        // css-post adds them to its `viteMetadata.importedAssets` (the
        // manifest's `assets`).
        let url_assets: Vec<String> = emitted[emitted_before..]
            .iter()
            .map(|(file, _)| file.clone())
            .collect();
        if !url_assets.is_empty() {
            chunk_css_assets.push((chunk.filename.to_string(), url_assets));
        }
        // Each file a url() emitted gets a manifest row keyed by its source
        // relative to the root, as vite:asset emits it with that
        // `originalFileName` (`src/bg.svg`), unless a row holds the key.
        for (source, url) in seen_assets.iter() {
            if seen_before.contains(source) {
                continue;
            }
            // The file this sheet's url() emitted (one rolldown emitted has
            // its own row, by the names rolldown recorded).
            let file = url;
            if !emitted[emitted_before..].iter().any(|(f, _)| f == file) {
                continue;
            }
            let key = match source.strip_prefix(root) {
                Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
                Err(_) => format!(
                    "_{}",
                    Path::new(file)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(file)
                ),
            };
            if !manifest_entries.iter().any(|e| e.key == key)
                && !manifest_assets.iter().any(|r| r.key == key)
            {
                manifest_assets.push(ManifestAsset::plain(key, file.clone()));
            }
        }
        sheets.push((chunk.as_ref(), sheet));
    }
    // The StyleX sheet joins the stylesheet the plugin's generateBundle picks
    // out of the bundle, whose assets Rolldown lists by file name: the first
    // `index-<hash>.css` (an `index.html` entry's), else the first
    // `style-<hash>.css`, else the first sheet, which may be a lazy chunk's.
    let stylex_sheet = {
        let mut names: Vec<&str> = sheets.iter().map(|(_, s)| s.name.as_str()).collect();
        names.sort_unstable();
        oj_stylex::plugin::pick_css_asset(&names).map(|at| names[at].to_string())
    };
    let stylex_sheet = stylex_sheet.and_then(|name| Some((name, stylex_css.take()?)));
    let mut written_sheets: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Each sheet's name with the facade of the chunk it belongs to, in order.
    let mut sheet_owners: Vec<(String, Option<String>)> = Vec::new();
    for (chunk, sheet) in sheets {
        let ChunkStylesheet {
            css,
            name: css_name,
            sources: _,
        } = sheet;
        sheet_owners.push((
            css_name.clone(),
            chunk.facade_module_id.as_ref().map(|f| f.to_string()),
        ));
        // Chunks sharing one sheet (the same bytes) write the file once;
        // every referencing chunk still records it in manifest_entries/
        // chunk_css. One rolldown emitted (a `?url` sheet of the same bytes)
        // is written already.
        if written_sheets.insert(css_name.clone()) && !rolldown_files.contains(&css_name) {
            let css = match &stylex_sheet {
                Some((name, stylex)) if *name == css_name => {
                    append_stylex(css, Some(stylex.as_str()))
                }
                _ => css,
            };
            if let Some(parent) = out_dir.join(&css_name).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(out_dir.join(&css_name), &css)?;
            emitted.push((css_name.clone(), css.len()));
        }
        for entry in manifest_entries.iter_mut() {
            if entry.file == chunk.filename.as_str() {
                entry.css.push(css_name.clone());
            }
        }
        chunk_css.push((chunk.filename.to_string(), css_name));
    }
    // Vite's css-post emits a chunk's sheet under the chunk's own original
    // file name (getChunkOriginalFileName: its facade module), and rolldown's
    // manifest adds a row per asset keyed by each of its original file names,
    // or `_<file>` when it has none, where no row holds the key. So a chunk
    // with a facade lists its sheet in its `css` alone (the chunk's row holds
    // the key; a dropped pure CSS chunk's sheet gets the row then, see
    // `drop_pure_css_chunks`), and a sheet of chunks without one (a group's)
    // gets a `_<sheet>` row. A sheet rolldown emitted (a `?url` import's) is
    // its asset, with the rows of that asset's names.
    for (css_name, _) in &sheet_owners {
        if rolldown_files.contains(css_name)
            || sheet_owners
                .iter()
                .any(|(name, facade)| name == css_name && facade.is_some())
        {
            continue;
        }
        let key = format!(
            "_{}",
            Path::new(css_name)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(css_name)
        );
        if !manifest_entries.iter().any(|e| e.key == key)
            && !manifest_assets.iter().any(|r| r.key == key)
        {
            manifest_assets.push(ManifestAsset::plain(key, css_name.clone()));
        }
    }
    Ok(chunk_css)
}

/// A chunk's stylesheet asset: its CSS modules' sheets in the chunk's module
/// order, `url()`s emitted, finished as one sheet, and named by its hash
/// before anything (StyleX) joins it, as Vite names the asset it emits.
#[derive(Debug)]
struct ChunkStylesheet {
    css: String,
    name: String,
    sources: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn chunk_stylesheet<'m>(
    chunk_name: &str,
    module_ids: impl IntoIterator<Item = &'m str>,
    css_map: &std::collections::HashMap<&str, &str>,
    root: &Path,
    out_dir: &Path,
    base: &str,
    opts: CssAssetOpts<'_>,
    emitted: &mut Vec<(String, usize)>,
    seen: &mut std::collections::HashMap<PathBuf, String>,
) -> anyhow::Result<Option<ChunkStylesheet>> {
    let mut css = String::new();
    let mut sources: Vec<String> = Vec::new();
    // The sheet as `renderBuiltUrl`'s host: Vite's `cssAssetName`, the
    // chunk's name with `.css` (a `?url` sheet's own name).
    let host_id = format!("{chunk_name}.css");
    let opts = CssAssetOpts {
        host: Some(UrlHost {
            id: &host_id,
            kind: HostKind::Css,
        }),
        ..opts
    };
    for mid in module_ids {
        if let Some(src) = css_map.get(mid) {
            sources.push(mid.to_string());
            let dir = Path::new(mid)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| root.to_path_buf());
            css.push_str(&rebase_css_urls(
                src, &dir, out_dir, base, opts, emitted, seen,
            ));
        }
    }
    if sources.is_empty() {
        return Ok(None);
    }
    // Finished as Vite's finalizeCss does: a sheet of nothing is `''` (the
    // callers emit it for a CSS entry alone), and named by the hash rolldown
    // gives the emitted source (the marker included, see `css_asset_hash`).
    let css = chunk_css_asset(&css, &opts.resolve)?;
    let name = render_asset_name(
        opts.asset_names,
        &crate::start_bundle::assets::sanitize_file_name(chunk_name),
        &css_asset_hash(&css),
        "css",
    );
    Ok(Some(ChunkStylesheet { css, name, sources }))
}

/// The stylesheets a page links for its entry chunk (Vite's
/// `getCssFilesForChunk`): the CSS of every chunk it reaches through static
/// imports, dependencies first, then its own, each once (no FOUC).
fn page_css_files<'a>(
    chunk_css: &'a [(String, String)],
    entry: &str,
    imports_map: &std::collections::HashMap<String, Vec<String>>,
) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for chunk in sync_chunks_in_order(&[entry], imports_map) {
        for (_, css) in chunk_css.iter().filter(|(c, _)| c == chunk) {
            if !out.contains(&css.as_str()) {
                out.push(css);
            }
        }
    }
    out
}

/// The polyfill's specifier, imported first by each page proxy, and the id it
/// resolves to (Vite's, whose chunk is named `modulepreload-polyfill`).
const MODULEPRELOAD_POLYFILL_SPEC: &str = "vite/modulepreload-polyfill";
const MODULEPRELOAD_POLYFILL_ID: &str = "\0vite/modulepreload-polyfill.js";

/// Vite's build import analysis, once the chunks are written: each
/// `__VITE_PRELOAD__` marker the import analysis plugin left becomes the
/// import's preload list (the lazy chunk, what it imports and their
/// stylesheets, when that is more than the chunk itself), with the chunk's
/// `__vite__mapDeps` table prepended, as Vite's generateBundle does after the
/// file names are fixed. Its sourcemap follows the edits.
pub(crate) fn apply_preload_helper(
    output: &rolldown::BundleOutput,
    out_dir: &Path,
    urls: &BuiltUrls,
    imports_map: &std::collections::HashMap<String, Vec<String>>,
    chunk_css: &[(String, String)],
    removed_pure: &std::collections::HashMap<String, Vec<String>>,
    module_preload: bool,
) -> anyhow::Result<()> {
    let mut css_of: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for (chunk, css) in chunk_css {
        css_of.entry(chunk.as_str()).or_default().push(css.as_str());
    }
    // The pure CSS chunks generateBundle dropped: a dependency of sheets
    // alone, as Vite's removedPureCssFilesCache answers for one.
    let removed_css_of: std::collections::HashMap<&str, Vec<&str>> = removed_pure
        .iter()
        .map(|(file, css)| (file.as_str(), css.iter().map(String::as_str).collect()))
        .collect();
    for asset in &output.assets {
        let rolldown_common::Output::Chunk(chunk) = asset else {
            continue;
        };
        let file = chunk.filename.to_string();
        let dep_url = |dep: &str| urls.preload_dep(dep, &file);
        let path = out_dir.join(&file);
        let Ok(code) = fs::read_to_string(&path) else {
            continue;
        };
        let dependency = |f: &str| -> Option<vite_preload::Dependency<'_>> {
            if let Some(css) = removed_css_of.get(f) {
                return Some(vite_preload::Dependency {
                    js: None,
                    imports: &[],
                    css: css.as_slice(),
                });
            }
            let (name, imports) = imports_map.get_key_value(f)?;
            Some(vite_preload::Dependency {
                js: Some(name.as_str()),
                imports: imports.as_slice(),
                css: css_of.get(f).map_or(&[][..], |v| v.as_slice()),
            })
        };
        let Some(vite_preload::FilledChunk {
            code: filled,
            table,
            spans,
        }) =
            vite_preload::fill_preload_markers(&code, &file, &dep_url, module_preload, &dependency)
        else {
            continue;
        };
        // The table goes first, after a hashbang line when there is one.
        let insert_at = if filled.starts_with("#!") {
            filled.find('\n').map_or(filled.len(), |i| i + 1)
        } else {
            0
        };
        let table = table.unwrap_or_default();
        let mut written = format!("{}{table}{}", &filled[..insert_at], &filled[insert_at..]);
        let from_line = u32::from(insert_at > 0);
        let inserted = (!table.is_empty()).then_some(from_line);
        let map_path = out_dir.join(format!("{file}.map"));
        if let Ok(map) = fs::read_to_string(&map_path) {
            if let Some(shifted) =
                vite_preload::shift_sourcemap(&map, &code, &file, &spans, inserted, true)
            {
                fs::write(&map_path, shifted)?;
            }
        } else if let Some((_, map)) = inline_sourcemap(&code) {
            // `build.sourcemap: 'inline'` (importAnalysisBuild.ts): the old
            // comment goes (the newline before it stays, as the regex replace
            // leaves it) and the remapped map is appended as a data URL.
            if let Some(shifted) =
                vite_preload::shift_sourcemap(&map, &code, &file, &spans, inserted, false)
            {
                if let Some(at) = written.rfind(INLINE_SOURCEMAP_COMMENT_HEAD) {
                    written.truncate(at);
                }
                written.push('\n');
                written.push_str(INLINE_SOURCEMAP_COMMENT);
                written.push_str(&b64(shifted.as_bytes()));
            }
        }
        fs::write(&path, written)?;
    }
    Ok(())
}

/// The inline map comment as Vite writes it (`genSourceMapUrl`); rolldown's
/// own carries `;charset=utf-8` before `;base64` (oxc_sourcemap's
/// `to_data_url`), which [`inline_sourcemap`] accepts too.
const INLINE_SOURCEMAP_COMMENT: &str = "//# sourceMappingURL=data:application/json;base64,";
const INLINE_SOURCEMAP_COMMENT_HEAD: &str = "//# sourceMappingURL=data:application/json;";

/// The map a chunk carries inline, decoded, with the offset its comment
/// starts at.
fn inline_sourcemap(code: &str) -> Option<(usize, String)> {
    use base64::Engine as _;
    let at = code.rfind(INLINE_SOURCEMAP_COMMENT_HEAD)?;
    let rest = &code[at + INLINE_SOURCEMAP_COMMENT_HEAD.len()..];
    let encoded = rest
        .strip_prefix("charset=utf-8;")
        .unwrap_or(rest)
        .strip_prefix("base64,")?
        .trim_end();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    Some((at, String::from_utf8(bytes).ok()?))
}

/// Node's `path.relative(root, id)` for a module id, the ssr manifest's key
/// (ssrManifestPlugin: `normalizePath(relative(config.root, id))`): a path
/// under the root relative to it, one outside it through `..`, and an id
/// that is no path (`\0vite/preload-helper.js`) as written, as
/// `path.relative` resolves it against the working directory, the root of a
/// `vite build`.
fn ssr_manifest_key(root: &Path, id: &str) -> String {
    if !id.starts_with('/') {
        return id.to_string();
    }
    let root: Vec<std::path::Component> = root.components().collect();
    let id: Vec<std::path::Component> = Path::new(id).components().collect();
    let common = root
        .iter()
        .zip(id.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<String> = vec!["..".to_string(); root.len() - common];
    parts.extend(
        id[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

/// Vite's `ssr-manifest.json` (ssrManifestPlugin's generateBundle, after
/// build-html's): for every module of the client bundle, keyed as
/// [`ssr_manifest_key`] and sorted (`sortObjectKeys`), the URLs under the
/// base a server renderer preloads when that module renders: its chunk and
/// the chunk's stylesheets for a non-entry chunk (an entry's tags are in the
/// page; under `cssCodeSplit: false` no chunk has a sheet), and the chunk's
/// `importedAssets` either way (a `?url` import's file, the page's own
/// assets on its entry). A chunk whose code holds the literal
/// `__vitePreload` (an unminified bundle's; minification mangles it) adds the
/// CSS deps map: each dynamic import's chunk, by file name, with the sheets
/// of the chunks it statically imports. An entry the page inlined is out of
/// the bundle by then.
#[allow(clippy::too_many_arguments)]
fn ssr_manifest(
    output: &rolldown::BundleOutput,
    root: &Path,
    base: &str,
    chunk_css: &[(String, String)],
    imports_map: &std::collections::HashMap<String, Vec<String>>,
    file_url_assets: &[(String, String)],
    page_html_assets: &[(String, HtmlAssets)],
    inlined_entries: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let css_of = |chunk: &str| -> Vec<&str> {
        chunk_css
            .iter()
            .filter(|(c, _)| c == chunk)
            .map(|(_, css)| css.as_str())
            .collect()
    };
    let mut imported_assets = chunk_imported_assets(&output.assets, file_url_assets);
    for (entry, assets) in page_html_assets {
        let list = imported_assets.entry(entry.clone()).or_default();
        for (_, file) in assets {
            if !list.contains(file) {
                list.push(file.clone());
            }
        }
    }
    let mut manifest: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for asset in &output.assets {
        let rolldown_common::Output::Chunk(chunk) = asset else {
            continue;
        };
        let file = chunk.filename.to_string();
        if inlined_entries.contains(&file) {
            continue;
        }
        let mut urls: Vec<String> = Vec::new();
        if !chunk.is_entry {
            urls.push(with_base(&file, base));
            urls.extend(css_of(&file).into_iter().map(|css| with_base(css, base)));
        }
        if let Some(assets) = imported_assets.get(file.as_str()) {
            urls.extend(assets.iter().map(|a| with_base(a, base)));
        }
        for module_id in &chunk.modules.keys {
            let list = manifest
                .entry(ssr_manifest_key(root, module_id))
                .or_default();
            for url in &urls {
                if !list.contains(url) {
                    list.push(url.clone());
                }
            }
        }
        if !chunk.code.contains(vite_preload::PRELOAD_METHOD) {
            continue;
        }
        for target in &chunk.dynamic_imports {
            let target = target.to_string();
            let mut deps: Vec<String> = Vec::new();
            let mut analyzed: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut stack = vec![target.clone()];
            while let Some(filename) = stack.pop() {
                if filename == file || !analyzed.insert(filename.clone()) {
                    continue;
                }
                if !imports_map.contains_key(&filename) {
                    continue;
                }
                deps.extend(
                    css_of(&filename)
                        .into_iter()
                        .map(|css| with_base(css, base)),
                );
                // `addDeps` recurses in import order; a stack reverses it.
                let imports = imports_map.get(&filename).cloned().unwrap_or_default();
                stack.extend(imports.into_iter().rev());
            }
            let key = target.rsplit('/').next().unwrap_or(&target).to_string();
            manifest.insert(key, deps);
        }
    }
    manifest
}

struct ManifestEntry {
    /// Manifest key: the entry's `src` path, or `_<filename>` for a shared chunk.
    key: String,
    name: String,
    file: String,
    src: Option<String>,
    is_entry: bool,
    is_dynamic_entry: bool,
    /// Statically-imported chunk filenames (remapped to manifest keys on output).
    imports: Vec<String>,
    dynamic_imports: Vec<String>,
    css: Vec<String>,
    /// Non-CSS asset files imported by this chunk (Vite's `importedAssets`).
    assets: Vec<String>,
}

/// A manifest row for an emitted asset (Vite: keyed by its original file name
/// relative to root, or `_<basename>` when unknown).
struct ManifestAsset {
    key: String,
    file: String,
    /// A CSS entry's sheet (Vite's cssEntriesMap): the chunk's name, the
    /// asset's names and `isEntry`.
    name: Option<String>,
    names: Vec<String>,
    is_entry: bool,
    /// The row's `src` when not the key: a deduped asset's row (one object
    /// under every original file name) names the first of them.
    src: Option<String>,
    /// A CSS entry's `assets`: the files its sheet names by url(). css-post
    /// moves the dropped entry chunk's `importedAssets` to the sheet's
    /// record, and the manifest plugin lists them under the sheet's row.
    assets: Vec<String>,
}

impl ManifestAsset {
    /// A plain asset row, `{file, src}`.
    fn plain(key: String, file: String) -> Self {
        Self {
            key,
            file,
            name: None,
            names: Vec::new(),
            is_entry: false,
            src: None,
            assets: Vec::new(),
        }
    }
}

/// A manifest row for an emitted stylesheet, keyed by its root-relative source
/// path (`_<basename>` for CSS that has no file, e.g. plugin-generated).
fn push_css_manifest_row(rows: &mut Vec<ManifestAsset>, root: &Path, src: &str, css_name: &str) {
    let src = src.split(['?', '#']).next().unwrap_or(src);
    let key = match Path::new(src).strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => format!(
            "_{}",
            Path::new(css_name)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(css_name)
        ),
    };
    if rows.iter().any(|r| r.key == key) {
        return;
    }
    rows.push(ManifestAsset::plain(key, css_name.to_string()));
}

/// Vite's `viteMetadata.importedAssets` per chunk, keyed by chunk file name:
/// the assets a chunk's code references (vite:asset's resolveFileUrl records
/// each `import.meta.ROLLUP_FILE_URL_` reference as rolldown resolves it, in
/// the chunk's order), from `file_url_assets` (chunk preliminary file name,
/// asset file). Without a record (a bundle built elsewhere), an asset a module
/// imported was emitted with the module's root-relative path as its original
/// file name, so the chunk containing that module imported it.
fn chunk_imported_assets(
    bundle: &[rolldown_common::Output],
    file_url_assets: &[(String, String)],
) -> std::collections::HashMap<String, Vec<String>> {
    use rolldown_common::Output;
    let mut map: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    if !file_url_assets.is_empty() {
        for out in bundle {
            let Output::Chunk(chunk) = out else { continue };
            let mut assets: Vec<String> = Vec::new();
            // Every file a chunk's `import.meta.ROLLUP_FILE_URL_` named, a
            // `?worker` entry's (emitted under its file name, no `name`)
            // included: vite:asset's resolveFileUrl records them all as the
            // chunk's imported assets.
            for (chunk_id, file) in file_url_assets {
                if *chunk_id == chunk.preliminary_filename && !assets.contains(file) {
                    assets.push(file.clone());
                }
            }
            if !assets.is_empty() {
                map.insert(chunk.filename.to_string(), assets);
            }
        }
        return map;
    }
    let mut by_original: Vec<(&str, String)> = Vec::new();
    for out in bundle {
        let Output::Asset(asset) = out else { continue };
        if asset.names.is_empty() {
            continue;
        }
        for orig in &asset.original_file_names {
            by_original.push((orig.as_str(), asset.filename.to_string()));
        }
    }
    if by_original.is_empty() {
        return map;
    }
    for out in bundle {
        let Output::Chunk(chunk) = out else { continue };
        let mut assets: Vec<String> = Vec::new();
        for id in &chunk.module_ids {
            let id = id.as_ref();
            let rel = id.split(['?', '#']).next().unwrap_or(id);
            for (orig, file) in &by_original {
                // The module's path, root-relative or absolute, at a path
                // boundary (`othersrc/a.png` is not `src/a.png`).
                let at_boundary = rel.ends_with(orig)
                    && (rel.len() == orig.len()
                        || rel.as_bytes()[rel.len() - orig.len() - 1] == b'/');
                if at_boundary && !assets.contains(file) {
                    assets.push(file.clone());
                }
            }
        }
        if !assets.is_empty() {
            map.insert(chunk.filename.to_string(), assets);
        }
    }
    map
}

/// Asset rows for the manifest, and each chunk's `assets` list (Vite keys an
/// asset row by its original file name, `_<basename>` when unknown).
fn manifest_asset_rows(
    bundle: &[rolldown_common::Output],
    file_url_assets: &[(String, String)],
    entries: &mut [ManifestEntry],
    rows: &mut Vec<ManifestAsset>,
) {
    use rolldown_common::Output;
    for out in bundle {
        let Output::Asset(asset) = out else { continue };
        if asset.names.is_empty() {
            continue;
        }
        let file = asset.filename.to_string();
        // rolldown's vite-manifest: a row per original file name (a deduped
        // asset has one per emit), `_<file>` for an asset with none.
        let keys: Vec<String> = if asset.original_file_names.is_empty() {
            vec![format!(
                "_{}",
                Path::new(&file)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&file)
            )]
        } else {
            asset.original_file_names.clone()
        };
        let first = keys.first().cloned();
        for key in keys {
            // A JS chunk generated from the same source keeps the key (Vite).
            if entries.iter().any(|e| e.key == key) || rows.iter().any(|r| r.key == key) {
                continue;
            }
            // `{file, src}`: rolldown's manifest names only a CSS entry's sheet.
            let mut row = ManifestAsset::plain(key.clone(), file.clone());
            // A deduped asset's rows, one under every original file name,
            // all name the first of them (sorted) as their `src`.
            if let Some(first) = &first {
                if *first != key {
                    row.src = Some(first.clone());
                }
            }
            rows.push(row);
        }
    }
    for (file, assets) in chunk_imported_assets(bundle, file_url_assets) {
        if let Some(entry) = entries.iter_mut().find(|e| e.file == file) {
            entry.assets = assets;
        }
    }
}

/// Vite's css-post under `cssCodeSplit: false`: the sheets in the order its
/// generateBundle collects them (`collect`): each entry chunk in bundle
/// order, a chunk's static imports depth first before the chunk's own
/// modules' sheets (in module order), then the chunks reached by dynamic
/// import, in the order they were met. A sheet no chunk holds follows, by
/// path.
fn css_bundle_order(
    bundle: &[rolldown_common::Output],
    sheets: Vec<(Arc<str>, Arc<str>)>,
) -> Vec<(Arc<str>, Arc<str>)> {
    use rolldown_common::Output;
    let chunks: std::collections::HashMap<&str, &rolldown_common::OutputChunk> = bundle
        .iter()
        .filter_map(|out| match out {
            Output::Chunk(c) => Some((c.filename.as_str(), c.as_ref())),
            _ => None,
        })
        .collect();
    // Each source's sheets (their indexes, in order), so a module finds its
    // own without a scan of them all.
    let mut by_source: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, (src, _)) in sheets.iter().enumerate() {
        by_source.entry(src.as_ref()).or_default().push(i);
    }
    struct Walk<'a> {
        chunks: &'a std::collections::HashMap<&'a str, &'a rolldown_common::OutputChunk>,
        sheets: &'a [(Arc<str>, Arc<str>)],
        by_source: &'a std::collections::HashMap<&'a str, Vec<usize>>,
        seen: std::collections::HashSet<&'a str>,
        used: std::collections::HashSet<usize>,
        dynamic: Vec<&'a str>,
        ordered: Vec<(Arc<str>, Arc<str>)>,
    }
    impl<'a> Walk<'a> {
        fn collect(&mut self, file: &'a str) {
            if !self.seen.insert(file) {
                return;
            }
            let Some(chunk) = self.chunks.get(file).copied() else {
                return;
            };
            for import in &chunk.imports {
                self.collect(import.as_str());
            }
            for import in &chunk.dynamic_imports {
                if !self.dynamic.contains(&import.as_str()) {
                    self.dynamic.push(import.as_str());
                }
            }
            for module in &chunk.modules.keys {
                let id: &str = module.as_ref();
                let path = id.split(['?', '#']).next().unwrap_or(id);
                for &i in self.by_source.get(path).into_iter().flatten() {
                    if self.used.insert(i) {
                        let (src, css) = &self.sheets[i];
                        self.ordered.push((Arc::clone(src), Arc::clone(css)));
                    }
                }
            }
        }
    }
    let mut walk = Walk {
        chunks: &chunks,
        sheets: &sheets,
        by_source: &by_source,
        seen: Default::default(),
        used: Default::default(),
        dynamic: Vec::new(),
        ordered: Vec::new(),
    };
    for out in bundle {
        if let Output::Chunk(c) = out {
            if c.is_entry {
                walk.collect(c.filename.as_str());
            }
        }
    }
    let mut at = 0;
    while at < walk.dynamic.len() {
        let file = walk.dynamic[at];
        walk.collect(file);
        at += 1;
    }
    let mut rest: Vec<(Arc<str>, Arc<str>)> = sheets
        .iter()
        .enumerate()
        .filter(|(i, _)| !walk.used.contains(i))
        .map(|(_, s)| s.clone())
        .collect();
    rest.sort();
    walk.ordered.extend(rest);
    walk.ordered
}

/// The manifest key of a chunk that has a facade module, an entry or a
/// dynamic entry alike: the module's id relative to the root (Vite's
/// `getChunkOriginalFileName`, `path.relative(root, facadeModuleId)` with
/// the NULs of a virtual id dropped). A source outside the root keeps its
/// `../` steps, and a query stays (`src/routes/a.tsx?tsr-split=component`).
/// A chunk with no facade is keyed `_<file name>` by the caller.
pub(crate) fn chunk_source_key(facade: Option<&str>, root: &Path) -> Option<String> {
    let facade = facade?;
    // oj's wrapper stands in for Start's virtual manifest module and takes
    // its key (Vite's chunk has that module as its facade).
    if facade == crate::start_bundle::alias::WRAPPER_ID {
        return Some(crate::start_bundle::alias::WRAPPER_VITE_KEY.to_string());
    }
    let id = facade.replace('\0', "");
    if !Path::new(&id).is_absolute() {
        return Some(id);
    }
    Some(relative_to(root, &id))
}

/// A file's name relative to `root`, climbing out of it (`../x`) for a
/// file elsewhere, as Vite names an asset's original file
/// (`path.relative(root, file)`); a relative `path` is itself.
pub(crate) fn root_relative(root: &Path, path: &str) -> String {
    if Path::new(path).is_absolute() {
        relative_to(root, path)
    } else {
        path.replace('\\', "/")
    }
}

/// Node's `path.relative(from, to)` for two absolute paths, `/`-separated.
fn relative_to(from: &Path, to: &str) -> String {
    let from: Vec<String> = from
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let to: Vec<&str> = to
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let shared = from
        .iter()
        .zip(&to)
        .take_while(|(a, b)| a.as_str() == **b)
        .count();
    let mut parts: Vec<&str> = vec![".."; from.len() - shared];
    parts.extend(&to[shared..]);
    parts.join("/")
}

/// A client bundle's `.vite/manifest.json` (`build.manifest`): a row per
/// chunk and per asset of `bundle`, as [`build_manifest`] lays them out,
/// with the stylesheets a caller emitted outside the bundle (`sheets`: each
/// source file and the file it was written as). A sheet is a row keyed by
/// its source, and is listed under `css` by every chunk holding its module.
pub(crate) fn vite_manifest(
    bundle: &[rolldown_common::Output],
    root: &Path,
    sheets: &ChunkSheets,
) -> serde_json::Value {
    use rolldown_common::Output;
    let mut entries = manifest_entries_from_bundle(bundle, root);
    let mut assets = Vec::new();
    manifest_asset_rows(bundle, &[], &mut entries, &mut assets);
    for out in bundle {
        let Output::Chunk(chunk) = out else { continue };
        let css = sheets.of(chunk);
        if css.is_empty() {
            continue;
        }
        // css-post emits a chunk's sheet under the chunk's original file
        // name; a chunk with no facade module has none, so the asset is
        // keyed `_<file>` and keeps a row (no JS chunk takes that key).
        if chunk.facade_module_id.is_none() {
            for file in sheets.own_of(chunk) {
                // A sheet a `?url` import emitted too is that asset, keyed
                // by its original file name (see the asset rows below).
                if sheets.asset_rows().iter().any(|(_, f)| **f == file) {
                    continue;
                }
                let key = format!(
                    "_{}",
                    Path::new(&file)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&file)
                );
                if !assets.iter().any(|a| a.key == key) {
                    assets.push(ManifestAsset::plain(key, file.clone()));
                }
            }
        }
        if let Some(entry) = entries
            .iter_mut()
            .find(|e| e.file == chunk.filename.as_str())
        {
            entry.css = css;
        }
    }
    for out in bundle {
        let Output::Chunk(chunk) = out else { continue };
        let assets = sheets.assets_of(chunk);
        if assets.is_empty() {
            continue;
        }
        if let Some(entry) = entries
            .iter_mut()
            .find(|e| e.file == chunk.filename.as_str())
        {
            entry.assets = assets;
        }
    }
    // Vite's css-post emits a chunk's sheet under the chunk's own original
    // file name (getChunkOriginalFileName), and the manifest keeps an asset
    // row only when no JS chunk holds that key: a sheet a chunk lists under
    // `css` has no row of its own.
    // A dropped pure CSS chunk with no facade module: its sheet's row is
    // keyed `_<file>` too (unless a `?url` import emitted the same sheet).
    for file in &sheets.pure_sheets {
        if sheets.asset_rows().iter().any(|(_, f)| *f == file) {
            continue;
        }
        let key = format!(
            "_{}",
            Path::new(file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(file)
        );
        if !assets.iter().any(|a| a.key == key) {
            assets.push(ManifestAsset::plain(key, file.clone()));
        }
    }
    for (source, file) in sheets.rows() {
        let Some(key) = chunk_source_key(source.to_str(), root) else {
            continue;
        };
        if entries.iter().any(|e| e.key == key || e.css.contains(file))
            || assets.iter().any(|a| a.key == key)
        {
            continue;
        }
        assets.push(ManifestAsset::plain(key, file.clone()));
    }
    for (source, file) in sheets.asset_rows() {
        // A worker bundle's file is listed on the worker's row alone (Vite
        // emits it with a `fileName`, which gets no row).
        if sheets.worker_assets.contains(file.as_str()) {
            continue;
        }
        // Vite's asset plugin emits a file under its root-relative name;
        // css-post emits a `?url` sheet under `cleanUrl(id)`, the absolute
        // path, and the manifest keys each by that `originalFileName`.
        let own = if crate::start_bundle::assets::is_style_path(&source.to_string_lossy()) {
            Some(source.to_string_lossy().replace('\\', "/"))
        } else {
            chunk_source_key(source.to_str(), root)
        };
        // A hook that emitted the file's bytes again under another original
        // file name (a Worker plugin's module file beside the `?url` import
        // of it): rolldown dedupes the two into one asset under every name,
        // sorted, each row naming the first as its `src`.
        // A server bundle's hook emission is a bundle asset of its own (none
        // of oj's synthesized files stands for it): its names count the same.
        let in_bundle = bundle.iter().filter_map(|out| match out {
            Output::Asset(asset) if asset.filename.as_str() == file.as_str() => {
                Some(asset.original_file_names.iter().cloned())
            }
            _ => None,
        });
        let mut keys: Vec<String> = own
            .into_iter()
            .chain(
                sheets
                    .asset_origins
                    .get(file)
                    .into_iter()
                    .flatten()
                    .cloned(),
            )
            .chain(in_bundle.flatten())
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let Some(first) = keys.first().cloned() else {
            continue;
        };
        for key in keys {
            if entries.iter().any(|e| e.key == key) || assets.iter().any(|a| a.key == key) {
                continue;
            }
            let mut row = ManifestAsset::plain(key.clone(), file.clone());
            if key != first {
                row.src = Some(first.clone());
            }
            assets.push(row);
        }
    }
    build_manifest_with_workers(&entries, &assets, &sheets.worker_rows)
}

// Build Vite-manifest entries directly from a bundle (chunks only; CSS is added
// later in the output stage). Used to expose `.vite/manifest.json` inside the
// generateBundle bundle for plugins that read it (e.g. @crxjs).
fn manifest_entries_from_bundle(
    bundle: &[rolldown_common::Output],
    root: &Path,
) -> Vec<ManifestEntry> {
    use rolldown_common::Output;
    let mut entries = Vec::new();
    for out in bundle {
        let Output::Chunk(chunk) = out else { continue };
        let filename = chunk.filename.to_string();
        let src = chunk_source_key(chunk.facade_module_id.as_ref().map(|f| f.as_ref()), root);
        let key = src.clone().unwrap_or_else(|| {
            format!(
                "_{}",
                Path::new(&filename)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&filename)
            )
        });
        entries.push(ManifestEntry {
            key,
            name: chunk.name.to_string(),
            file: filename,
            src,
            is_entry: chunk.is_entry,
            is_dynamic_entry: chunk.is_dynamic_entry,
            imports: chunk.imports.iter().map(|i| i.to_string()).collect(),
            dynamic_imports: chunk
                .dynamic_imports
                .iter()
                .map(|i| i.to_string())
                .collect(),
            css: Vec::new(),
            assets: Vec::new(),
        });
    }
    entries
}

// serialize_bundle plus a synthetic `.vite/manifest.json` asset, so a plugin's
// generateBundle can read the Vite build manifest from the bundle the way it
// would under Vite (with build.manifest enabled).
pub(crate) fn serialize_bundle_with_vite_manifest(
    bundle: &[rolldown_common::Output],
    root: &Path,
    sheets: Option<&ChunkSheets>,
) -> String {
    let manifest = manifest_json(bundle, root, sheets);
    BundleJson {
        bundle,
        sheets,
        manifest: Some(manifest),
        texts: true,
    }
    .to_string()
}

/// Vite's build manifest for the bundle, as `.vite/manifest.json` holds it.
fn manifest_json(
    bundle: &[rolldown_common::Output],
    root: &Path,
    sheets: Option<&ChunkSheets>,
) -> String {
    match sheets {
        Some(sheets) => vite_manifest(bundle, root, sheets),
        None => {
            let mut entries = manifest_entries_from_bundle(bundle, root);
            let mut assets = Vec::new();
            manifest_asset_rows(bundle, &[], &mut entries, &mut assets);
            build_manifest(&entries, &assets)
        }
    }
    .to_string()
}

fn build_manifest(entries: &[ManifestEntry], assets: &[ManifestAsset]) -> serde_json::Value {
    build_manifest_with_workers(entries, assets, &[])
}

/// [`build_manifest`] with the worker bundles' rows after the others. The
/// rows are sorted by key, as rolldown's native vite-manifest plugin keeps
/// them (a BTreeMap); Vite's worker cache then assigns its `_worker_` rows
/// onto the parsed object, so those follow in the order it made the bundles.
fn build_manifest_with_workers(
    entries: &[ManifestEntry],
    assets: &[ManifestAsset],
    worker_rows: &[(String, serde_json::Value)],
) -> serde_json::Value {
    // Vite's manifest references imports/dynamicImports by manifest KEY, not by
    // output filename, so build a filename -> key map first.
    let file_to_key: std::collections::HashMap<&str, &str> = entries
        .iter()
        .map(|e| (e.file.as_str(), e.key.as_str()))
        .collect();
    let remap = |files: &[String]| -> Vec<serde_json::Value> {
        files
            .iter()
            .filter_map(|f| {
                file_to_key
                    .get(f.as_str())
                    .map(|k| serde_json::Value::from(*k))
            })
            .collect()
    };
    let mut sorted: std::collections::BTreeMap<String, serde_json::Value> =
        std::collections::BTreeMap::new();
    for e in entries {
        let mut row = serde_json::Map::new();
        row.insert("file".into(), e.file.clone().into());
        row.insert("name".into(), e.name.clone().into());
        if let Some(src) = &e.src {
            row.insert("src".into(), src.clone().into());
        }
        if e.is_entry {
            row.insert("isEntry".into(), true.into());
        }
        if e.is_dynamic_entry {
            row.insert("isDynamicEntry".into(), true.into());
        }
        let imports = remap(&e.imports);
        if !imports.is_empty() {
            row.insert("imports".into(), imports.into());
        }
        let dyn_imports = remap(&e.dynamic_imports);
        if !dyn_imports.is_empty() {
            row.insert("dynamicImports".into(), dyn_imports.into());
        }
        if !e.css.is_empty() {
            row.insert("css".into(), e.css.clone().into());
        }
        if !e.assets.is_empty() {
            row.insert("assets".into(), e.assets.clone().into());
        }
        sorted.insert(e.key.clone(), serde_json::Value::Object(row));
    }
    for a in assets {
        // rolldown's ManifestChunk field order: file, name, names, src, isEntry.
        let mut row = serde_json::Map::new();
        row.insert("file".into(), a.file.clone().into());
        if let Some(name) = &a.name {
            row.insert("name".into(), name.clone().into());
        }
        if a.is_entry {
            row.insert("names".into(), a.names.clone().into());
        }
        row.insert(
            "src".into(),
            a.src.clone().unwrap_or_else(|| a.key.clone()).into(),
        );
        if a.is_entry {
            row.insert("isEntry".into(), true.into());
        }
        // Vite's manifest plugin adds a CSS entry's `assets` after the row's
        // other fields.
        if !a.assets.is_empty() {
            row.insert("assets".into(), a.assets.clone().into());
        }
        sorted.insert(a.key.clone(), serde_json::Value::Object(row));
    }
    let mut map = serde_json::Map::new();
    for (key, row) in sorted {
        map.insert(key, row);
    }
    for (key, row) in worker_rows {
        map.insert(key.clone(), row.clone());
    }
    serde_json::Value::Object(map)
}

pub(crate) mod built_url;
pub(crate) mod bundle_graph;
mod html_tags;
pub(crate) mod package_dts;
pub(crate) mod vite_preload;

use built_url::{BuiltUrls, HostKind, PageUrls, UrlHost, UrlKind};

// The plugin-API build contract (emitFile, generateBundle, hook gating, ...)
// end to end through `build`: real plugins in the in-process host, assertions
// on dist/. Ported from process-level e2e scripts.
#[cfg(test)]
mod plugin_api_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A `generateBundle` or `writeBundle` hook's bundle names its files
    /// and leaves their text to the lookup; the eager form carries it.
    #[test]
    fn the_hooks_bundle_leaves_the_texts_to_the_lookup() {
        use rolldown_common::{Output, OutputAsset, StrOrBytes};
        let bundle = vec![
            Output::Asset(Arc::new(OutputAsset {
                names: vec!["note".into()],
                original_file_names: vec![],
                filename: "assets/note.txt".into(),
                source: StrOrBytes::Str("hello".into()),
            })),
            Output::Asset(Arc::new(OutputAsset {
                names: vec![],
                original_file_names: vec![],
                filename: "assets/pic.png".into(),
                source: StrOrBytes::Bytes(vec![1, 2, 3]),
            })),
        ];
        let (json, texts) = serialize_bundle_for_hooks(&bundle, None, None);
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&json).unwrap();
        let note = map["assets/note.txt"].as_object().unwrap();
        assert_eq!(note["type"], "asset");
        assert_eq!(note["fileName"], "assets/note.txt");
        assert!(
            !note.contains_key("source"),
            "the text stays with the lookup: {note:?}"
        );
        assert_eq!(texts("assets/note.txt").as_deref(), Some("hello"));
        // A binary asset's bytes travel base64 under the marker the host
        // decodes to the Uint8Array a hook reads as `source`.
        assert_eq!(texts("assets/pic.png").as_deref(), Some("\0base64:AQID"));
        assert_eq!(texts("assets/none.txt"), None);
        let eager: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&serialize_bundle(&bundle)).unwrap();
        assert_eq!(eager["assets/note.txt"]["source"], "hello");
        assert_eq!(eager["assets/pic.png"]["source"], serde_json::Value::Null);
    }

    /// The config and app env `build` resolves before running a phase.
    fn phase_inputs(root: &Path, mode: &str) -> (oj_config::OjConfig, oj_env::AppEnv) {
        let mut config = oj_config::load_with(root, "build", mode).unwrap();
        oj_server::plugins::adopt_vite_config_values(&mut config, root, None, "build", mode)
            .unwrap();
        let app_env = build_app_env(root, &config, mode).unwrap();
        (config, app_env)
    }

    fn scratch(name: &str) -> PathBuf {
        // pid-keyed and cleaned before use, never after: a later run reclaims
        // the dir, and nothing deletes a directory the process cwd (moved by
        // an in-process host's boot chdir) might still point at.
        let dir = std::env::temp_dir().join(format!("oj-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // The generic SSR prod bundle executes under Node, so a runner-backed ssr
    // environment's condition list (workerd-shaped, the plugin runtime's) must
    // not steer it: same source selection as the dev loader and the unbundled
    // SSR resolver — runner-backed takes Vite's Node server semantics, a plain
    // config's list passes verbatim.
    #[test]
    fn ssr_rolldown_conditions_swap_to_node_semantics_when_runner_backed() {
        let from = |json: &str| -> oj_config::OjConfig { serde_json::from_str(json).unwrap() };
        let root = Path::new("/some/app");

        let runner_backed = from(
            r#"{ "ssr": { "runnerBacked": true, "resolve": {
                "conditions": ["workerd", "worker", "module", "browser", "development|production"] } } }"#,
        );
        let conditions = rolldown_resolve(root, &runner_backed, "ssr")
            .unwrap()
            .condition_names
            .unwrap();
        assert_eq!(
            conditions,
            oj_resolver::rolldown_conditions(oj_config::node_server_conditions(
                &runner_backed,
                false
            ))
        );
        assert!(conditions.contains(&"node".to_string()));
        assert!(!conditions.contains(&"workerd".to_string()));
        assert!(!conditions.contains(&"browser".to_string()));

        // Not runner-backed: the user's ssr list passes verbatim (prod-mapped).
        let plain = from(
            r#"{ "ssr": { "resolve": { "conditions": ["custom", "development|production"] } } }"#,
        );
        let conditions = rolldown_resolve(root, &plain, "ssr")
            .unwrap()
            .condition_names
            .unwrap();
        assert!(conditions.contains(&"custom".to_string()));
        assert!(conditions.contains(&"production".to_string()));
        assert!(!conditions.contains(&"node".to_string()));

        // The client environment never takes the swap.
        let conditions = rolldown_resolve(root, &runner_backed, "client")
            .unwrap()
            .condition_names
            .unwrap();
        assert!(conditions.contains(&"browser".to_string()));
        assert!(!conditions.contains(&"node".to_string()));

        // `ssr.target: "webworker"`: the ssr bundle itself targets a worker
        // runtime and never executes under Node, so even runner-backed it
        // keeps the environment's own conditions instead of the Node swap.
        let worker_target = from(
            r#"{ "ssr": { "runnerBacked": true, "target": "webworker", "resolve": {
                "conditions": ["workerd", "worker", "module", "browser", "development|production"] } } }"#,
        );
        let conditions = rolldown_resolve(root, &worker_target, "ssr")
            .unwrap()
            .condition_names
            .unwrap();
        assert!(conditions.contains(&"workerd".to_string()));
        assert!(!conditions.contains(&"node".to_string()));

        // ... and a node (default) target still swaps.
        let node_target = from(
            r#"{ "ssr": { "runnerBacked": true, "target": "node", "resolve": {
                "conditions": ["workerd", "development|production"] } } }"#,
        );
        let conditions = rolldown_resolve(root, &node_target, "ssr")
            .unwrap()
            .condition_names
            .unwrap();
        assert_eq!(
            conditions,
            oj_resolver::rolldown_conditions(oj_config::node_server_conditions(
                &node_target,
                false
            ))
        );
        assert!(!conditions.contains(&"workerd".to_string()));
        // rolldown adds `import` or `require` per import kind: the list never
        // carries one, or a `require()` would match `import` too.
        assert!(!conditions.contains(&"import".to_string()));
    }

    // Vite's pkg.main fallback at the build seam: dev's OjResolver appends
    // "main" to an adopted Vite-shaped (main-less) mainFields list, so the
    // rolldown build must resolve with the same appended list — or the same
    // import resolves in dev and fails in the build.
    #[test]
    fn rolldown_main_fields_carry_vites_main_fallback() {
        let from = |json: &str| -> oj_config::OjConfig { serde_json::from_str(json).unwrap() };
        let root = Path::new("/some/app");
        let vite_shaped = from(
            r#"{ "resolve": { "mainFields": ["browser", "module", "jsnext:main", "jsnext"] } }"#,
        );
        let fields = rolldown_resolve(root, &vite_shaped, "client")
            .unwrap()
            .main_fields
            .unwrap();
        assert_eq!(
            fields,
            ["browser", "module", "jsnext:main", "jsnext", "main"].map(String::from)
        );
        // A list already naming main is untouched (no duplicate, no reorder).
        let named = from(r#"{ "resolve": { "mainFields": ["main", "module"] } }"#);
        let fields = rolldown_resolve(root, &named, "client")
            .unwrap()
            .main_fields
            .unwrap();
        assert_eq!(fields, ["main", "module"].map(String::from));
        // No user list: Vite's client defaults (constants.ts), `main` appended.
        let resolve = rolldown_resolve(root, &from("{}"), "client").unwrap();
        assert_eq!(
            resolve.main_fields.unwrap(),
            ["browser", "module", "jsnext:main", "jsnext", "main"].map(String::from)
        );
        assert_eq!(
            resolve.extensions.unwrap(),
            [".mjs", ".js", ".mts", ".ts", ".jsx", ".tsx", ".json"].map(String::from)
        );
        assert_eq!(
            resolve.alias_fields.unwrap(),
            vec![vec!["browser".to_string()]]
        );
        // Without `browser` among the mainFields, no browser-field remap.
        let no_browser = from(r#"{ "resolve": { "mainFields": ["module", "jsnext:main"] } }"#);
        assert_eq!(
            rolldown_resolve(root, &no_browser, "client")
                .unwrap()
                .alias_fields
                .unwrap(),
            Vec::<Vec<String>>::new()
        );
        // The `development|production` condition follows isProduction.
        let dev = rolldown_resolve_for(root, &from("{}"), "client", false).unwrap();
        assert!(dev
            .condition_names
            .unwrap()
            .iter()
            .any(|c| c == "development"));
        assert!(resolve
            .condition_names
            .unwrap()
            .iter()
            .any(|c| c == "production"));
    }

    // The ssr bundle never resolves through the top-level mainFields: Vite's
    // environments don't inherit them, and a resolved config carries the
    // CLIENT defaults there (`browser` first), which would pick UMD entries
    // whose named exports CJS analysis cannot see.
    #[test]
    fn rolldown_ssr_main_fields_drop_browser() {
        let from = |json: &str| -> oj_config::OjConfig { serde_json::from_str(json).unwrap() };
        let root = Path::new("/some/app");
        let adopted = from(
            r#"{ "resolve": { "mainFields": ["browser", "module", "jsnext:main", "jsnext"] } }"#,
        );
        assert_eq!(
            rolldown_resolve(root, &adopted, "ssr")
                .unwrap()
                .main_fields
                .unwrap(),
            ["module", "jsnext:main", "jsnext", "main"].map(String::from)
        );
        // The ssr environment's own list is the one source that applies.
        let env = from(
            r#"{ "resolve": { "mainFields": ["browser"] },
                 "environments": { "ssr": { "resolve": { "mainFields": ["module", "main"] } } } }"#,
        );
        assert_eq!(
            rolldown_resolve(root, &env, "ssr")
                .unwrap()
                .main_fields
                .unwrap(),
            ["module", "main"].map(String::from)
        );
    }

    #[test]
    fn out_dir_emptiable_follows_vite_and_never_counts_root_as_inside() {
        let root = scratch("emptiable-root");
        let outside = scratch("emptiable-outside");
        let inside = root.join("dist");
        fs::create_dir_all(&inside).unwrap();
        // Vite's default: inside root is emptied ...
        assert!(out_dir_emptiable(&root, &inside, None, false));
        // ... an outDir equal to root is NOT inside (startsWith(root + "/")) ...
        assert!(!out_dir_emptiable(&root, &root, None, false));
        // ... and an outside one is left alone.
        assert!(!out_dir_emptiable(&root, &outside, None, false));
        // An explicit setting wins either way.
        assert!(out_dir_emptiable(&root, &outside, Some(true), false));
        assert!(!out_dir_emptiable(&root, &inside, Some(false), false));
    }

    #[test]
    fn prepare_out_dir_refuses_to_empty_the_project_root_but_still_empties_dist() {
        let root = scratch("prepare-root");
        fs::write(root.join("index.html"), "<html></html>").unwrap();
        fs::write(root.join("main.js"), "export {};").unwrap();

        // outDir == root with an explicit emptyOutDir would delete the sources the
        // build reads; refuse instead of destroying the project.
        let err = prepare_out_dir(&root, &root, Some(true))
            .unwrap_err()
            .to_string();
        assert!(err.contains("project root"), "{err}");
        assert!(root.join("index.html").exists() && root.join("main.js").exists());

        // With Vite's default rule an equal path is simply not emptied.
        prepare_out_dir(&root, &root, None).unwrap();
        assert!(root.join("index.html").exists() && root.join("main.js").exists());

        // A real inside outDir is still emptied, keeping only .git.
        let dist = root.join("dist");
        fs::create_dir_all(dist.join(".git")).unwrap();
        fs::write(dist.join("stale.js"), "old").unwrap();
        prepare_out_dir(&root, &dist, None).unwrap();
        assert!(!dist.join("stale.js").exists());
        assert!(dist.join(".git").is_dir());
    }

    #[tokio::test]
    async fn module_preload_configuration_controls_production_links() {
        for (index, (config_name, config, expected)) in [
            (
                "oj.config.json",
                r#"{"build":{"modulePreload":false,"rollupOptions":{"input":["index.html","other.html"]}}}"#,
                false,
            ),
            (
                "vite.config.mjs",
                "export default { build: { modulePreload: false, rollupOptions: { input: [\"index.html\", \"other.html\"] } } };",
                false,
            ),
            (
                "oj.config.json",
                r#"{"build":{"modulePreload":{"polyfill":false},"rollupOptions":{"input":["index.html","other.html"]}}}"#,
                true,
            ),
            (
                "oj.config.json",
                r#"{"build":{"rollupOptions":{"input":["index.html","other.html"]}}}"#,
                true,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let suffix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!("oj-module-preload-{suffix}-{index}"));
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
            fs::write(root.join(config_name), config).unwrap();
            fs::write(
                root.join("index.html"),
                r#"<html><head></head><body><script type="module" src="/first.js"></script></body></html>"#,
            )
            .unwrap();
            // A second page sharing a module, so the build has a shared
            // chunk the pages modulepreload (one page is one entry).
            fs::write(
                root.join("other.html"),
                r#"<html><head></head><body><script type="module" src="/second.js"></script></body></html>"#,
            )
            .unwrap();
            fs::write(
                root.join("first.js"),
                r#"import { shared } from "./shared.js"; window.first = shared;"#,
            )
            .unwrap();
            fs::write(
                root.join("second.js"),
                r#"import { shared } from "./shared.js"; window.second = shared;"#,
            )
            .unwrap();
            fs::write(root.join("shared.js"), r#"export const shared = "ready";"#).unwrap();

            build(root.clone(), Some("production"), &tokio::runtime::Handle::current(), CliOptions::default())
                .await
                .expect("synthetic shared-chunk fixture should build");

            let html = fs::read_to_string(root.join("dist/index.html")).unwrap();
            assert_eq!(
                html.contains("rel=\"modulepreload\""),
                expected,
                "{config_name}: {config}\n{html}"
            );
        }
    }

    // `oj build` expands an aliased glob through `resolve.alias` (Vite's
    // toAbsoluteGlob -> resolveId), with root-absolute keys.
    #[test]
    fn expand_import_meta_resolves_aliased_globs() {
        let dir = scratch("expand-import-meta-alias");
        fs::create_dir_all(dir.join("src/assets")).unwrap();
        fs::write(dir.join("src/assets/hero.png"), "png").unwrap();
        let id = dir.join("src/App.tsx").to_string_lossy().into_owned();
        let alias = vec![("@".to_string(), dir.join("src").display().to_string())];
        let out = expand_import_meta(
            &id,
            "const m = import.meta.glob(\"@/assets/*.png\");\n",
            &dir,
            &alias,
        )
        .expect("aliased glob expands");
        assert!(
            out.contains(r#""/src/assets/hero.png": () => import("./assets/hero.png")"#),
            "{out}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expand_import_meta_reports_only_real_changes() {
        // No marker at all.
        assert_eq!(
            expand_import_meta(
                "/app/src/a.ts",
                "export const a = 1;\n",
                Path::new("/app"),
                &[]
            ),
            None
        );
        // A plain string-literal dynamic import is left alone by the expander,
        // so the hook must not report it as changed (the sourcemap regression).
        assert_eq!(
            expand_import_meta(
                "/app/src/r.tsx",
                "const P = lazy(() => import(\"./pages/P\"));\n",
                Path::new("/app"),
                &[]
            ),
            None
        );
        // node_modules is excluded from dynamic-import-vars expansion.
        assert_eq!(
            expand_import_meta(
                "/app/node_modules/x/index.js",
                "export const c = (n) => import(`./c/${n}.js`);\n",
                Path::new("/app"),
                &[]
            ),
            None
        );

        // A variable dynamic import that matches files really changes.
        let dir = scratch("expand-import-meta");
        fs::create_dir_all(dir.join("locales")).unwrap();
        fs::write(dir.join("locales/en.json"), "{}").unwrap();
        let id = dir.join("main.js").to_string_lossy().into_owned();
        let out = expand_import_meta(
            &id,
            "const load = (l) => import(`./locales/${l}.json`);\n",
            &dir,
            &[],
        )
        .expect("matching variable dynamic import expands");
        // Vite's form: the helper over the glob's object, the template kept
        // as the runtime path, and the glob expanded in the same pass.
        assert!(
            out.contains("import __variableDynamicImportRuntimeHelper from \"\\0rolldown_dynamic_import_helper.js\""),
            "{out}"
        );
        assert!(
            out.contains("__variableDynamicImportRuntimeHelper("),
            "{out}"
        );
        assert!(
            out.contains("${l}"),
            "original template kept as runtime arg: {out}"
        );
        assert!(
            out.contains("\"./locales/en.json\""),
            "glob expanded: {out}"
        );
        assert!(!out.contains("import.meta.glob"), "glob expanded: {out}");
        fs::remove_dir_all(&dir).unwrap();
    }

    // The transform hook must answer `None` for a module it did not change: a
    // `Some(code)` with the default map makes rolldown push
    // `SourcemapChainElement::Omitted`, which empties that module's mappings, so
    // every route-split file with a plain `import("./x")` silently lost its
    // sourcemap when `build.sourcemap` was on.
    #[tokio::test]
    async fn production_sourcemap_keeps_mappings_for_plain_dynamic_import_modules() {
        let root = scratch("smap-dynimp");
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("oj.config.json"),
            r#"{"build":{"sourcemap":true,"minify":false}}"#,
        )
        .unwrap();
        fs::write(
            root.join("index.html"),
            r#"<html><head></head><body><script type="module" src="/src/main.js"></script></body></html>"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("src/pages")).unwrap();
        fs::write(
            root.join("src/pages/about.js"),
            "export const name = \"about\";\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.js"),
            "export function load() {\n  return import(\"./pages/about.js\");\n}\nwindow.__LOAD = load;\n",
        )
        .unwrap();

        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect("plain dynamic import fixture should build");

        let map_path = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.starts_with("index-") && name.ends_with(".map")
            })
            .expect("index-*.map emitted");
        let map: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&map_path).unwrap()).unwrap();
        let sources: Vec<&str> = map["sources"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s.as_str())
            .collect();
        // Load-bearing: a multi-module chunk would carry sibling mappings anyway,
        // so check the dynamic-import module itself is still mapped.
        assert!(
            sources.iter().any(|s| s.ends_with("src/main.js")),
            "src/main.js missing from {}: {sources:?}",
            map_path.display()
        );
        assert!(
            !map["mappings"].as_str().unwrap_or("").is_empty(),
            "empty mappings in {}",
            map_path.display()
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn module_type_for_id_infers_from_extension() {
        use rolldown_common::ModuleType;
        // Vite derives the transform lang from the id's extension (query
        // stripped); oj mirrors it for plugin-loaded/virtual modules.
        assert!(matches!(
            module_type_for_id("~icons/ph/x.jsx"),
            ModuleType::Jsx
        ));
        assert!(matches!(
            module_type_for_id("/v/comp.tsx?used"),
            ModuleType::Tsx
        ));
        assert!(matches!(
            module_type_for_id("virtual:mod.ts"),
            ModuleType::Ts
        ));
        assert!(matches!(module_type_for_id("a.mts"), ModuleType::Ts));
        assert!(matches!(module_type_for_id("a.cts"), ModuleType::Ts));
        assert!(matches!(
            module_type_for_id("data.json#x"),
            ModuleType::Json
        ));
        assert!(matches!(module_type_for_id("mod.mjs"), ModuleType::Js));
        assert!(matches!(module_type_for_id("plain.js"), ModuleType::Js));
        // Extensionless virtual ids default to JavaScript.
        assert!(matches!(
            module_type_for_id("\0virtual:store"),
            ModuleType::Js
        ));
    }

    #[test]
    fn normalize_input_entries_covers_string_array_object() {
        assert_eq!(
            normalize_input_entries(&serde_json::json!("index.html")),
            vec![("index".to_string(), "index.html".to_string())]
        );
        assert_eq!(
            normalize_input_entries(&serde_json::json!("src/pages/options/index.html")),
            vec![(
                "index".to_string(),
                "src/pages/options/index.html".to_string()
            )]
        );
        assert_eq!(
            normalize_input_entries(&serde_json::json!(["a.html", "b.html"])),
            vec![
                ("a".to_string(), "a.html".to_string()),
                ("b".to_string(), "b.html".to_string()),
            ]
        );
        let obj = normalize_input_entries(&serde_json::json!({
            "admin": "src/admin.html",
            "app": "src/app.html",
        }));
        assert!(obj.contains(&("admin".to_string(), "src/admin.html".to_string())));
        assert!(obj.contains(&("app".to_string(), "src/app.html".to_string())));
        assert_eq!(obj.len(), 2);
    }

    #[test]
    fn resolve_html_ref_is_relative_to_the_page_or_root() {
        let root = Path::new("/proj");
        let page_dir = Path::new("/proj/src/pages/options");
        // Root-absolute refs resolve against the project root.
        assert_eq!(
            resolve_html_ref("/src/main.tsx", page_dir, root),
            PathBuf::from("/proj/src/main.tsx")
        );
        // Relative refs resolve against the HTML file's own directory.
        assert_eq!(
            resolve_html_ref("./index.tsx", page_dir, root),
            PathBuf::from("/proj/src/pages/options/index.tsx")
        );
        // `..` is resolved lexically so the path matches rolldown's facade id.
        assert_eq!(
            resolve_html_ref("../../main.tsx", page_dir, root),
            PathBuf::from("/proj/src/main.tsx")
        );
        assert_eq!(
            resolve_html_ref("main.tsx", page_dir, root),
            PathBuf::from("/proj/src/pages/options/main.tsx")
        );
    }

    #[tokio::test]
    async fn copy_public_dir_configuration_controls_production_assets() {
        for (index, (config_name, config, copied)) in [
            (
                "oj.config.json",
                r#"{"build":{"copyPublicDir":false}}"#,
                false,
            ),
            (
                "vite.config.mjs",
                "export default { build: { copyPublicDir: false } };",
                false,
            ),
            (
                "oj.config.json",
                r#"{"build":{"copyPublicDir":true}}"#,
                true,
            ),
            ("oj.config.json", "{}", true),
        ]
        .into_iter()
        .enumerate()
        {
            let suffix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!("oj-copy-public-dir-{suffix}-{index}"));
            fs::create_dir_all(root.join("public")).unwrap();
            fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
            fs::write(root.join(config_name), config).unwrap();
            fs::write(
                root.join("index.html"),
                r#"<html><body><script type="module" src="/main.js"></script></body></html>"#,
            )
            .unwrap();
            fs::write(root.join("main.js"), "window.ready = true;").unwrap();
            fs::write(root.join("public/asset.txt"), "public asset").unwrap();

            build(
                root.clone(),
                Some("production"),
                &tokio::runtime::Handle::current(),
                CliOptions::default(),
            )
            .await
            .expect("synthetic public-directory fixture should build");

            assert_eq!(
                root.join("dist/asset.txt").is_file(),
                copied,
                "{config_name}: {config}"
            );
            assert!(root.join("dist/index.html").is_file());
        }
    }

    /// Vite's alias plugin runs ahead of every resolver in a build too: the
    /// first entry that matches, in the written order, wins over tsconfig
    /// `paths` (whose exact key names a declaration file here), and an alias
    /// to a `paths` name still resolves through the `paths`. rolldown's own
    /// `alias` option went after the `paths`, so the build bundled the
    /// declaration file.
    #[tokio::test]
    async fn the_build_takes_aliases_before_tsconfig_paths() {
        for (name, alias, want, not) in [
            (
                "specific-first",
                r#"{ "@/integrations/supabase/client": "./src/appBackend.ts", "~lib": "@/lib", "@": "./src" }"#,
                "app-backend",
                "generated-client",
            ),
            (
                "at-first",
                r#"[{ "find": "@", "replacement": "./src" }, { "find": "~lib", "replacement": "@/lib" }, { "find": "@/integrations/supabase/client", "replacement": "./src/appBackend.ts" }]"#,
                "generated-client",
                "app-backend",
            ),
        ] {
            let root = scratch(&format!("build-alias-order-{name}"));
            for (file, body) in [
                ("package.json", r#"{"type":"module"}"#.to_string()),
                ("oj.config.json", format!(r#"{{ "resolve": {{ "alias": {alias} }} }}"#)),
                (
                    "tsconfig.json",
                    r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/integrations/supabase/client": ["./src/types/client.d.ts"], "@/*": ["./src/*"] } } }"#.to_string(),
                ),
                (
                    "index.html",
                    r#"<html><body><script type="module" src="/src/main.ts"></script></body></html>"#.to_string(),
                ),
                (
                    "src/main.ts",
                    "import { who } from \"@/integrations/supabase/client\";\nimport { helper } from \"~lib/helper\";\nconsole.log(who, helper);\n".to_string(),
                ),
                ("src/lib/helper.ts", "export const helper = \"lib-helper\";\n".to_string()),
                (
                    "src/integrations/supabase/client.ts",
                    "export const who = \"generated-client\";\n".to_string(),
                ),
                ("src/appBackend.ts", "export const who = \"app-backend\";\n".to_string()),
                ("src/types/client.d.ts", "export declare const who: string;\n".to_string()),
            ] {
                let path = root.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, body).unwrap();
            }
            build(
                root.clone(),
                Some("production"),
                &tokio::runtime::Handle::current(),
                CliOptions::default(),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            let js: String = fs::read_dir(root.join("dist/assets"))
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
                .map(|e| fs::read_to_string(e.path()).unwrap())
                .collect();
            assert!(js.contains(want), "{name}: {want} bundled:\n{js}");
            assert!(!js.contains(not), "{name}: {not} not bundled:\n{js}");
            assert!(
                js.contains("lib-helper"),
                "{name}: ~lib through paths:\n{js}"
            );
        }
    }

    /// Vite's build resolves an id `vite:resolve` leaves through rolldown's
    /// own resolver, whose tsconfig (on by default) applies `paths` natively
    /// whether or not the app turns them on: the exact key first, as oxc
    /// does. `vite build` with neither vite-tsconfig-paths nor
    /// `resolve.tsconfigPaths` bundles the exact key's file, and so does
    /// `oj build`.
    #[tokio::test]
    async fn the_build_applies_tsconfig_paths_as_vites_build_does() {
        let root = scratch("build-paths-neither");
        for (file, body) in [
            ("package.json", r#"{"type":"module"}"#),
            ("vite.config.mjs", "export default {};\n"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/x": ["./src/a.ts"], "@/*": ["./src/*"], "evpkg": ["./src/evshim.ts"] } } }"#,
            ),
            ("src/evshim.ts", "export const ev = \"the-shim\";\n"),
            (
                "node_modules/evpkg/package.json",
                r#"{"name":"evpkg","type":"module","main":"index.js"}"#,
            ),
            (
                "node_modules/evpkg/index.js",
                "export const ev = \"the-package\";\n",
            ),
            (
                "index.html",
                r#"<html><body><script type="module" src="/src/main.ts"></script></body></html>"#,
            ),
            (
                "src/main.ts",
                "import { x } from \"@/x\";\nimport { ev } from \"evpkg\";\nconsole.log(x, ev);\n",
            ),
            ("src/a.ts", "export const x = \"exact-key\";\n"),
            ("src/x.ts", "export const x = \"star\";\n"),
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
        let js: String = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(js.contains("exact-key") && !js.contains("\"star\""), "{js}");
        // vite:resolve resolves the package before rolldown's own resolver
        // would map the `paths` key.
        assert!(
            js.contains("the-package") && !js.contains("the-shim"),
            "{js}"
        );
    }

    /// A worker bundle resolves as Vite builds one, through the same resolve
    /// plugins: a `paths` key named like an installed package leaves the
    /// package, as vite:resolve finds it before rolldown's own resolver maps
    /// the key. The worker's bundle had no `paths` step and took the shim.
    #[tokio::test]
    async fn a_worker_bundle_applies_tsconfig_paths_as_vites_build_does() {
        let root = scratch("build-worker-paths");
        for (file, body) in [
            ("package.json", r#"{"type":"module"}"#),
            ("vite.config.mjs", "export default {};\n"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "evpkg": ["./src/evshim.ts"] } } }"#,
            ),
            (
                "index.html",
                r#"<html><body><script type="module" src="/src/main.ts"></script></body></html>"#,
            ),
            (
                "src/main.ts",
                "new Worker(new URL(\"./worker.ts\", import.meta.url), { type: \"module\" });\n",
            ),
            (
                "src/worker.ts",
                "import { ev } from \"evpkg\";\nself.postMessage(ev);\n",
            ),
            ("src/evshim.ts", "export const ev = \"the-shim\";\n"),
            (
                "node_modules/evpkg/package.json",
                r#"{"name":"evpkg","type":"module","main":"index.js"}"#,
            ),
            (
                "node_modules/evpkg/index.js",
                "export const ev = \"the-package\";\n",
            ),
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
        let js: String = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(
            js.contains("the-package") && !js.contains("the-shim"),
            "{js}"
        );
    }

    /// A RegExp alias find tests and replaces as JavaScript in a build too:
    /// an anchored `^@\/lib$` leaves `@/lib/helper` to `@`, and `$1` carries
    /// the capture.
    #[tokio::test]
    async fn the_build_applies_regex_alias_finds_as_vite() {
        let root = scratch("build-regex-alias");
        for (file, body) in [
            ("package.json", r#"{"type":"module"}"#),
            (
                "vite.config.mjs",
                "import path from \"node:path\";\nconst src = (p) => path.resolve(import.meta.dirname, \"src\", p);\nexport default { resolve: { alias: [{ find: /^@\\/lib$/, replacement: src(\"wrong.ts\") }, { find: /^~(.*)$/, replacement: src(\"$1\") }, { find: \"@\", replacement: src(\"\") }] } };\n",
            ),
            (
                "index.html",
                r#"<html><body><script type="module" src="/src/main.ts"></script></body></html>"#,
            ),
            (
                "src/main.ts",
                "import { helper } from \"@/lib/helper\";\nimport { other } from \"~other\";\nconsole.log(helper, other);\n",
            ),
            ("src/lib/helper.ts", "export const helper = \"lib-helper\";\n"),
            ("src/other.ts", "export const other = \"tilde-other\";\n"),
            ("src/wrong.ts", "export const helper = \"wrong-file\";\n"),
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
        let js: String = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(
            js.contains("lib-helper") && !js.contains("wrong-file"),
            "{js}"
        );
        assert!(js.contains("tilde-other"), "{js}");
    }

    /// With `baseUrl` (the shadcn and Lovable templates' `"."`), a package
    /// still resolves as the bundle's own resolver resolves it: its `import`
    /// entry for an import, its `require` entry for a CJS dependency's
    /// `require()`. The `paths` step took over every bare import there, with
    /// rolldown's condition list (which leaves `import` to the import kind),
    /// so it bundled the `default` (CJS) entry, and a `require()` got the
    /// `import` one.
    #[tokio::test]
    async fn a_base_url_leaves_package_entries_to_the_bundle() {
        let root = scratch("build-base-url-entries");
        for (file, body) in [
            ("package.json", r#"{"type":"module"}"#),
            ("vite.config.mjs", "export default {};\n"),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "baseUrl": "." } }"#,
            ),
            (
                "index.html",
                r#"<html><body><script type="module" src="/src/main.ts"></script></body></html>"#,
            ),
            (
                "src/main.ts",
                "import { e } from \"dualpkg\";\nimport c from \"cjsdep\";\nconsole.log(e, c);\n",
            ),
            (
                "node_modules/dualpkg/package.json",
                r#"{"name":"dualpkg","exports":{".":{"import":"./esm.mjs","require":"./cjs.cjs","default":"./cjs.cjs"}}}"#,
            ),
            (
                "node_modules/dualpkg/esm.mjs",
                "export const e = \"dual-esm\";\n",
            ),
            (
                "node_modules/dualpkg/cjs.cjs",
                "exports.e = \"dual-cjs\";\n",
            ),
            (
                "node_modules/cjsdep/package.json",
                r#"{"name":"cjsdep","main":"index.js"}"#,
            ),
            (
                "node_modules/cjsdep/index.js",
                "module.exports = require(\"reqpkg\");\n",
            ),
            (
                "node_modules/reqpkg/package.json",
                r#"{"name":"reqpkg","exports":{".":{"import":"./esm.mjs","require":"./cjs.cjs"}}}"#,
            ),
            (
                "node_modules/reqpkg/esm.mjs",
                "export default \"req-esm\";\n",
            ),
            (
                "node_modules/reqpkg/cjs.cjs",
                "module.exports = \"req-cjs\";\n",
            ),
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
        let js: String = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(js.contains("dual-esm") && !js.contains("dual-cjs"), "{js}");
        assert!(js.contains("req-cjs") && !js.contains("req-esm"), "{js}");
    }

    /// A plugin's `this.resolve` in a build answers with the build's own
    /// resolve settings, as Vite's plugin container resolves through
    /// vite:resolve with them: `resolve.tsconfigPaths` maps `@/x`. With no
    /// setting, the bare resolver it fell back to ignored the config.
    #[tokio::test]
    async fn a_plugins_this_resolve_in_a_build_follows_the_config() {
        let root = scratch("build-this-resolve-paths");
        for (file, body) in [
            ("package.json", r#"{"type":"module"}"#),
            (
                "vite.config.mjs",
                "export default { resolve: { tsconfigPaths: true }, plugins: [{ name: \"probe\", async transform(code, id) { if (!id.endsWith(\"main.ts\")) return null; const r = await this.resolve(\"@/x\", id); return code.replace(\"__RESOLVED__\", r ? r.id.split(\"/\").pop() : \"unresolved\"); } }] };\n",
            ),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
            ),
            (
                "index.html",
                r#"<html><body><script type="module" src="/src/main.ts"></script></body></html>"#,
            ),
            ("src/main.ts", "console.log(\"__RESOLVED__\");\n"),
            ("src/x.ts", "export const x = 1;\n"),
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
        let js: String = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(js.contains("x.ts") && !js.contains("unresolved"), "{js}");
    }

    /// A Cloudflare worker's `paths` step looks a package up as that
    /// environment resolves (its conditions), as vite:resolve answers ahead
    /// of rolldown's native `paths` for a key that names a package.
    #[test]
    fn a_workers_paths_step_resolves_packages_under_its_conditions() {
        let root = scratch("build-worker-paths-conditions");
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for (file, body) in [
            ("package.json", r#"{"type":"module"}"#),
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "paths": { "pkg": ["./src/shim.ts"] } } }"#,
            ),
            ("src/main.ts", "import \"pkg\";\n"),
            ("src/shim.ts", ""),
            (
                "node_modules/pkg/package.json",
                r#"{"name":"pkg","exports":{"workerd":"./worker.js","default":"./node.js"}}"#,
            ),
            ("node_modules/pkg/worker.js", ""),
            ("node_modules/pkg/node.js", ""),
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let config = oj_config::OjConfig::default();
        let importer = root.join("src/main.ts");
        let answer = |conditions: Option<Vec<String>>| {
            build_resolver_with(
                &root,
                &config,
                "ssr",
                oj_resolver::TsconfigPaths::Neither,
                conditions,
            )
            .unwrap()
            .tsconfig_answer(&importer, "pkg", true)
        };
        assert_eq!(
            answer(Some(vec!["workerd".into(), "import".into()])),
            oj_resolver::TsconfigAnswer::File(root.join("node_modules/pkg/worker.js"))
        );
        assert_eq!(
            answer(None),
            oj_resolver::TsconfigAnswer::File(root.join("node_modules/pkg/node.js"))
        );
    }

    /// Vite's define plugin: a browser bundle gets `process.env` -> `{}` (so an
    /// arbitrary `process.env.X` is `undefined`, not a ReferenceError) and
    /// NODE_ENV inlined; a server bundle keeps `process.env` (keepProcessEnv).
    #[tokio::test]
    async fn client_build_defines_process_env_to_an_empty_object_and_ssr_keeps_it() {
        let root = scratch("process-env-define");
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("index.html"),
            r#"<html><body><script type="module" src="/main.js"></script></body></html>"#,
        )
        .unwrap();
        fs::write(
            root.join("main.js"),
            "export const probe = [process.env.SOME_FLAG, globalThis.process.env.OTHER, process.env.NODE_ENV];\n\
             window.probe = probe;\n",
        )
        .unwrap();
        fs::write(
            root.join("server.js"),
            "export const flag = process.env.SOME_FLAG;\n",
        )
        .unwrap();

        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect("client build");
        let mut client = String::new();
        for entry in fs::read_dir(root.join("dist/assets")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().is_some_and(|e| e == "js") {
                client.push_str(&fs::read_to_string(p).unwrap());
            }
        }
        assert!(
            !client.contains("process.env"),
            "client bundle still reads process.env:\n{client}"
        );
        assert!(client.contains("\"production\"") || client.contains("`production`"));

        let (config, app_env) = phase_inputs(&root, "production");
        build_ssr(
            &root,
            &root.join("dist-ssr"),
            &[("server".to_string(), "server.js".to_string())],
            "production",
            &config,
            &app_env,
            oj_config::Sourcemap::Off,
            &CliOptions::default(),
            &tokio::runtime::Handle::current(),
        )
        .await
        .expect("ssr build");
        // `server.js` under a `"type": "module"` package, `server.mjs` otherwise,
        // as Vite names an SSR entry.
        let server = ["dist-ssr/server.js", "dist-ssr/server.mjs"]
            .iter()
            .find_map(|f| fs::read_to_string(root.join(f)).ok())
            .expect("the ssr entry was written");
        assert!(
            server.contains("process.env.SOME_FLAG"),
            "ssr bundle must keep process.env:\n{server}"
        );
    }

    /// Vite's build-html asset pass: attribute references to source assets are
    /// emitted hashed (or inlined under assetsInlineLimit, never for a link
    /// icon/manifest or a fragment svg), publicDir references get the base
    /// prefix, srcset candidates are handled one by one, and external,
    /// missing and `vite-ignore` references stay as written.
    #[tokio::test]
    async fn html_asset_attributes_are_rewritten_like_vite() {
        let root = scratch("html-asset-attrs");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("public")).unwrap();
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("vite.config.mjs"),
            "export default { base: '/app/' };",
        )
        .unwrap();
        fs::write(root.join("src/big.png"), vec![7u8; 9000]).unwrap();
        fs::write(root.join("src/big-2x.png"), vec![8u8; 9000]).unwrap();
        fs::write(root.join("src/tiny.png"), vec![9u8; 40]).unwrap();
        fs::write(
            root.join("src/icon.svg"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect id=\"r\"/></svg>",
        )
        .unwrap();
        fs::write(root.join("public/logo.png"), vec![1u8; 100]).unwrap();
        fs::write(root.join("src/main.js"), "console.log(1);").unwrap();
        fs::write(
            root.join("index.html"),
            "<html><head>\n\
             <link rel=\"icon\" href=\"./src/icon.svg\">\n\
             <link rel=\"manifest\" href=\"/manifest.webmanifest\">\n\
             <meta property=\"og:image\" content=\"/src/big.png\">\n\
             <meta name=\"description\" content=\"/src/big.png\">\n\
             </head><body>\n\
             <img src=\"./src/big.png\" alt=\"a\">\n\
             <img src='src/tiny.png' srcset=\"./src/big.png 1x, ./src/big-2x.png 2x\">\n\
             <img src=\"/logo.png\">\n\
             <img src=\"https://example.com/x.png\">\n\
             <img vite-ignore src=\"./src/big.png\">\n\
             <video poster=\"src/big.png\" src=\"/missing.mp4\"></video>\n\
             <svg><use href=\"./src/icon.svg#r\"></use></svg>\n\
             <script type=\"module\" src=\"/src/main.js\"></script></body></html>",
        )
        .unwrap();
        fs::write(root.join("public/manifest.webmanifest"), "{}").unwrap();

        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect("html asset fixture should build");
        let html = fs::read_to_string(root.join("dist/index.html")).unwrap();
        let big = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n.starts_with("big-") && !n.starts_with("big-2x") && n.ends_with(".png"))
            .expect("big.png emitted hashed");
        let big_url = format!("/app/assets/{big}");
        assert!(
            html.contains(&format!("<img src=\"{big_url}\" alt=\"a\">")),
            "{html}"
        );
        assert!(
            html.contains(&format!(
                "<meta property=\"og:image\" content=\"{big_url}\">"
            )),
            "{html}"
        );
        assert!(
            html.contains("<meta name=\"description\" content=\"/src/big.png\">"),
            "{html}"
        );
        assert!(
            html.contains(&format!(
                "<video poster=\"{big_url}\" src=\"/missing.mp4\">"
            )),
            "{html}"
        );
        assert!(
            html.contains(&format!("srcset=\"{big_url} 1x, /app/assets/big-2x-")),
            "{html}"
        );
        // small: inlined, keeping the page's single quotes
        assert!(html.contains("<img src='data:image/png;base64,"), "{html}");
        // link icon is never inlined, and its fragment use shares the same file
        assert!(
            html.contains("<link rel=\"icon\" href=\"/app/assets/icon-"),
            "{html}"
        );
        assert!(
            html.contains("<use href=\"/app/assets/icon-") && html.contains(".svg#r\">"),
            "{html}"
        );
        // publicDir references get the base prefix
        assert!(
            html.contains("<link rel=\"manifest\" href=\"/app/manifest.webmanifest\">"),
            "{html}"
        );
        assert!(html.contains("<img src=\"/app/logo.png\">"), "{html}");
        // left alone: external, vite-ignore (the attribute alone dropped, as
        // Vite cuts its source span), missing file
        assert!(
            html.contains("<img src=\"https://example.com/x.png\">"),
            "{html}"
        );
        assert!(html.contains("<img  src=\"./src/big.png\">"), "{html}");
        assert!(!html.contains("vite-ignore"), "{html}");
    }

    /// `build.lib` from vite.config: Vite's entry forms, default formats
    /// (es+umd for one entry, es+cjs for several), file names from the package
    /// name and `type`, and `cssFileName`.
    #[tokio::test]
    async fn vite_config_build_lib_is_honored_with_vite_naming() {
        // One string entry in a `type: module` package named `@scope/my-lib`.
        let root = scratch("vite-lib-single");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"@scope/my-lib","type":"module"}"#,
        )
        .unwrap();
        fs::write(
            root.join("src/index.ts"),
            "import './style.css';\nexport const add = (a: number, b: number) => a + b;\n",
        )
        .unwrap();
        fs::write(root.join("src/style.css"), ".a{color:red}").unwrap();
        fs::write(
            root.join("vite.config.mjs"),
            "export default { build: { lib: { entry: 'src/index.ts', name: 'MyLib' } } };",
        )
        .unwrap();
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect("vite.config build.lib should build");
        assert!(
            root.join("dist/my-lib.js").is_file(),
            "es output named after the unscoped package"
        );
        assert!(
            root.join("dist/my-lib.umd.cjs").is_file(),
            "umd is a default format; .cjs under type module"
        );
        assert!(root.join("dist/my-lib.css").is_file());
        assert!(!root.join("dist/index.js").exists());

        // Several aliased entries in a commonjs package: es+cjs, per-entry names.
        let root = scratch("vite-lib-multi");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("package.json"), r#"{"name":"multi"}"#).unwrap();
        fs::write(root.join("src/a.ts"), "export const a = 1;\n").unwrap();
        fs::write(root.join("src/b.ts"), "export const b = 2;\n").unwrap();
        fs::write(
            root.join("vite.config.mjs"),
            "export default { build: { lib: { entry: { main: 'src/a.ts', extra: 'src/b.ts' }, cssFileName: 'theme' } } };",
        )
        .unwrap();
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect("multi-entry lib should build");
        for f in ["main.mjs", "extra.mjs", "main.js", "extra.js"] {
            assert!(root.join("dist").join(f).is_file(), "missing {f}");
        }
        assert!(
            !root.join("dist/main.umd.js").exists(),
            "umd is not a default with several entries"
        );

        // umd without a name is Vite's error, not a silent es-only build.
        let root = scratch("vite-lib-noname");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("package.json"), r#"{"name":"noname"}"#).unwrap();
        fs::write(root.join("src/index.ts"), "export const a = 1;\n").unwrap();
        fs::write(
            root.join("vite.config.mjs"),
            "export default { build: { lib: { entry: 'src/index.ts', formats: ['umd'] } } };",
        )
        .unwrap();
        let err = build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect_err("umd needs build.lib.name");
        assert!(err.to_string().contains("build.lib.name"), "{err}");
    }

    /// A package root as the published packages look: a `type: module`
    /// manifest with a dependency (`jose`, two subpaths) and a devDependency
    /// (`tiny`), both installed, and two entries, one nested.
    fn package_fixture(name: &str) -> PathBuf {
        let root = scratch(name);
        fs::create_dir_all(root.join("src/protocols/mcp")).unwrap();
        fs::create_dir_all(root.join("node_modules/jose")).unwrap();
        fs::create_dir_all(root.join("node_modules/tiny")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"@x/pkg","type":"module","dependencies":{"jose":"^5"},"devDependencies":{"tiny":"*"},"exports":{".":{"types":"./dist/index.d.ts"}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("node_modules/jose/package.json"),
            r#"{"name":"jose","type":"module","version":"5.0.0","exports":{".":"./index.js","./sub":"./sub.js"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("node_modules/jose/index.js"),
            "export const jose = 'JOSE_MAIN_BODY';\n",
        )
        .unwrap();
        fs::write(
            root.join("node_modules/jose/sub.js"),
            "export const sub = 'JOSE_SUB_BODY';\n",
        )
        .unwrap();
        fs::write(
            root.join("node_modules/tiny/package.json"),
            r#"{"name":"tiny","type":"module","version":"1.0.0","exports":"./index.js","browser":{"os":false}}"#,
        )
        .unwrap();
        // `os` is a builtin under platform `node`; the `browser` field map
        // (`false`) is a browser build's, which tsdown never applies.
        fs::write(
            root.join("node_modules/tiny/index.js"),
            "import { platform } from \"os\";\nexport const tiny = 'TINY_BODY' + platform();\n",
        )
        .unwrap();
        fs::write(
            root.join("src/index.ts"),
            "import { readFileSync } from \"node:fs\";\nimport { sub } from \"jose/sub\";\nimport { tiny } from \"tiny\";\nexport const readConfigFile = (p: string): string => readFileSync(p, \"utf8\") + sub + tiny;\nexport const version = __PKG_VERSION__;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/protocols/mcp/index.ts"),
            "import { jose } from \"jose\";\nexport const protocol = jose;\n",
        )
        .unwrap();
        // An app's vite.config beside the package: not the package's config,
        // and never read (it would fail).
        fs::write(
            root.join("vite.config.mjs"),
            "throw new Error('vite.config is not for a package build');\n",
        )
        .unwrap();
        root
    }

    async fn build_root(root: &Path) -> anyhow::Result<()> {
        build(
            root.to_path_buf(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
    }

    /// The `package` section builds as tsdown builds: entries named by their
    /// path from the common directory, `.js`/`.cjs` under `fixedExtension:
    /// false`, dependencies external with their subpaths, devDependencies
    /// bundled, builtins kept, no minify, no `import.meta.env` rewrite, the
    /// vite.config beside it ignored.
    #[tokio::test]
    async fn a_package_section_builds_with_tsdowns_names_extensions_and_dependency_rule() {
        let root = package_fixture("pkg-dual");
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":["src/index.ts","src/protocols/mcp/index.ts"],"format":["cjs","esm"],"fixedExtension":false,"define":{"__PKG_VERSION__":"\"1.2.3\""}}}"#,
        )
        .unwrap();
        build_root(&root).await.expect("package build");
        for f in [
            "index.js",
            "index.cjs",
            "protocols/mcp/index.js",
            "protocols/mcp/index.cjs",
        ] {
            assert!(root.join("dist").join(f).is_file(), "missing dist/{f}");
        }
        assert!(!root.join("dist/index2.js").exists(), "no stem collision");
        let es = fs::read_to_string(root.join("dist/index.js")).unwrap();
        assert!(es.contains("readFileSync"), "names kept, no minify:\n{es}");
        assert!(
            es.contains("from \"node:fs\""),
            "a builtin stays an import:\n{es}"
        );
        assert!(
            es.contains("from \"jose/sub\""),
            "a dependency's subpath stays external:\n{es}"
        );
        assert!(
            es.contains("TINY_BODY") && !es.contains("from \"tiny\""),
            "a devDependency is bundled:\n{es}"
        );
        assert!(
            es.contains("from \"os\""),
            "the builtin a browser field maps away stays, as under platform node:\n{es}"
        );
        assert!(es.contains("\"1.2.3\""), "define applied:\n{es}");
        assert!(!es.contains("JOSE_SUB_BODY"), "{es}");
        let cjs = fs::read_to_string(root.join("dist/index.cjs")).unwrap();
        assert!(
            cjs.contains("require(\"jose/sub\")") && cjs.contains("require(\"node:fs\")"),
            "{cjs}"
        );
        assert!(
            cjs.contains("readFileSync"),
            "cjs not minified either:\n{cjs}"
        );
        let nested = fs::read_to_string(root.join("dist/protocols/mcp/index.js")).unwrap();
        assert!(
            nested.contains("from \"jose\"") && !nested.contains("JOSE_MAIN_BODY"),
            "{nested}"
        );
    }

    /// `deps.alwaysBundle` inlines a dependency, `deps.neverBundle` keeps a
    /// devDependency out, and `deps.onlyBundle` fails the build over a
    /// node_modules package it does not name.
    #[tokio::test]
    async fn package_deps_lists_override_the_manifest_and_only_bundle_checks_the_bundle() {
        let root = package_fixture("pkg-deps");
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":"src/index.ts","fixedExtension":false,"define":{"__PKG_VERSION__":"0"},"deps":{"alwaysBundle":["jose"],"neverBundle":["tiny"]}}}"#,
        )
        .unwrap();
        build_root(&root).await.expect("package build");
        let es = fs::read_to_string(root.join("dist/index.js")).unwrap();
        assert!(
            es.contains("JOSE_SUB_BODY"),
            "alwaysBundle covers the subpath:\n{es}"
        );
        assert!(
            es.contains("from \"tiny\"") && !es.contains("TINY_BODY"),
            "neverBundle:\n{es}"
        );

        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":"src/index.ts","define":{"__PKG_VERSION__":"0"},"deps":{"onlyBundle":["other"]}}}"#,
        )
        .unwrap();
        let err = build_root(&root)
            .await
            .expect_err("tiny is bundled but not allowed");
        assert!(
            err.to_string().contains("`tiny`") && err.to_string().contains("onlyBundle"),
            "{err}"
        );
        assert!(
            !root.join("dist/index.mjs").exists(),
            "the disallowed bundle does not stay on disk"
        );

        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":"src/index.ts","define":{"__PKG_VERSION__":"0"},"deps":{"onlyBundle":["tiny"]}}}"#,
        )
        .unwrap();
        build_root(&root).await.expect("tiny is allowed");
        assert!(
            root.join("dist/index.mjs").is_file(),
            "fixedExtension defaults on under node"
        );
    }

    /// `dts` writes TypeScript's per-file declarations beside the JS, rooted
    /// at the entries' common directory: `.d.ts` beside `.js`, and for a
    /// `.cjs` or `.mjs` file a `.d.cts` / `.d.mts` twin whose relative
    /// specifiers point at the twins. `dts.compilerOptions` wins over the
    /// tsconfig (no declaration maps here).
    #[tokio::test]
    async fn dts_writes_per_file_declarations_with_a_twin_per_js_extension() {
        let root = scratch("pkg-dts");
        fs::create_dir_all(root.join("src/protocols/mcp")).unwrap();
        fs::create_dir_all(root.join("src/util")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"@x/typed","type":"module","exports":{".":{"types":"./dist/index.d.ts"}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("tsconfig.json"),
            // `declarationDir` and `noEmitOnError` are the package's for
            // tsc; the package build overrides both. Comments and a trailing
            // comma, as tsc reads them.
            "// the package's tsconfig\n{\"compilerOptions\":{\"target\":\"ES2022\",\"module\":\"ESNext\",\"moduleResolution\":\"bundler\",\"strict\":true,\"declaration\":true,\"declarationMap\":true,\"declarationDir\":\"types-out\",\"noEmitOnError\":true,\"skipLibCheck\":true,\"lib\":[\"ES2022\"],},\"include\":[\"src\",\"scripts\"]}",
        )
        .unwrap();
        // An ambient declaration the tsconfig includes and nothing imports:
        // part of the program all the same.
        fs::write(
            root.join("src/env.d.ts"),
            "declare module \"*.txt\" { const text: string; export default text; }\n",
        )
        .unwrap();
        fs::write(root.join("src/banner.txt"), "hi").unwrap();
        // An `@types` package under the root, included by default as tsc
        // includes it: the project file sits in the root for that.
        fs::create_dir_all(root.join("node_modules/@types/node")).unwrap();
        fs::write(
            root.join("node_modules/@types/node/package.json"),
            r#"{"name":"@types/node","version":"1.0.0","types":"index.d.ts"}"#,
        )
        .unwrap();
        fs::write(
            root.join("node_modules/@types/node/index.d.ts"),
            "declare module \"node:fs\" { export function readFileSync(p: string, e: string): string; }\n",
        )
        .unwrap();
        fs::write(root.join("src/types.ts"), "export type Id = string & { __id: true };\nexport interface Options { retries: number }\n").unwrap();
        fs::write(
            root.join("src/util/index.ts"),
            "import { readFileSync } from \"node:fs\";\nimport text from \"../banner.txt\";\nexport const twice = (n: number): number => n * 2;\nexport const banner = readFileSync(\"banner.txt\", \"utf8\");\nexport const greeting = text;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/index.ts"),
            "import type { Options } from \"./types\";\nexport * from \"./util\";\nexport type { Id } from \"./types.js\";\nexport function run(options: Options): Promise<import(\"./types\").Id> { return Promise.resolve(String(options.retries) as import(\"./types\").Id); }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/protocols/mcp/index.ts"),
            "import type { Id } from \"../../types\";\nexport const protocol = (id: Id): string => id;\n",
        )
        .unwrap();
        // Included by the tsconfig, reached by no entry: not emitted.
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(root.join("scripts/dev.ts"), "export const dev = 1;\n").unwrap();
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":["src/index.ts","src/protocols/mcp/index.ts"],"format":["cjs","esm"],"fixedExtension":false,"dts":{"compilerOptions":{"declarationMap":false}}}}"#,
        )
        .unwrap();
        build_root(&root).await.expect("dts build");
        for f in [
            "index.js",
            "index.cjs",
            "index.d.ts",
            "index.d.cts",
            "types.d.ts",
            "types.d.cts",
            "util/index.d.ts",
            "util/index.d.cts",
            "protocols/mcp/index.d.ts",
            "protocols/mcp/index.d.cts",
        ] {
            assert!(root.join("dist").join(f).is_file(), "missing dist/{f}");
        }
        assert!(
            !root.join("dist/dev.d.ts").exists() && !root.join("dist/scripts").exists(),
            "only what the entries reach"
        );
        assert!(
            !root.join("dist/index.d.ts.map").exists(),
            "dts.compilerOptions.declarationMap: false"
        );
        assert!(
            !root.join("dist/index.d.mts").exists(),
            "no .mjs file, so no .d.mts"
        );
        let dts = fs::read_to_string(root.join("dist/index.d.ts")).unwrap();
        assert!(
            dts.contains("from \"./types.js\"") && dts.contains("from \"./util/index.js\""),
            "node16 wants the file named in an ES module:\n{dts}"
        );
        let cts = fs::read_to_string(root.join("dist/index.d.cts")).unwrap();
        assert!(cts.contains("from \"./types.cjs\""), "{cts}");
        assert!(
            cts.contains("from \"./types.cjs\"") && !cts.contains("types.js"),
            "{cts}"
        );
        assert!(
            cts.contains("from \"./util/index.cjs\""),
            "a directory import names its index:\n{cts}"
        );
        assert!(
            cts.contains("import(\"./types.cjs\")"),
            "import types too:\n{cts}"
        );
        let nested = fs::read_to_string(root.join("dist/protocols/mcp/index.d.cts")).unwrap();
        assert!(nested.contains("from \"../../types.cjs\""), "{nested}");

        // ESM only under tsdown's default extension: `.d.mts` alone.
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":"src/index.ts","dts":{"compilerOptions":{"declarationMap":false}}}}"#,
        )
        .unwrap();
        build_root(&root).await.expect("esm-only dts build");
        assert!(root.join("dist/index.mjs").is_file() && root.join("dist/index.d.mts").is_file());
        assert!(
            !root.join("dist/index.d.ts").exists(),
            "no plain .js, so the .d.ts tree goes"
        );
        let mts = fs::read_to_string(root.join("dist/index.d.mts")).unwrap();
        assert!(
            mts.contains("from \"./types.mjs\"") && mts.contains("from \"./util/index.mjs\""),
            "{mts}"
        );

        // A type error does not hold the declarations back; a config that
        // cannot emit fails the build.
        fs::write(
            root.join("src/util/index.ts"),
            "import { readFileSync } from \"node:fs\";\nimport text from \"../banner.txt\";\nexport const twice = (n: number): string => n * 2;\nexport const banner = readFileSync(\"banner.txt\", \"utf8\");\nexport const greeting = text;\n",
        )
        .unwrap();
        build_root(&root)
            .await
            .expect("declarations despite a type error, as under tsdown");
        assert!(root.join("dist/util/index.d.mts").is_file());
        let util = fs::read_to_string(root.join("dist/util/index.d.mts")).unwrap();
        assert!(
            util.contains("banner: string"),
            "`node:fs` resolved through @types/node under the root:\n{util}"
        );
        assert!(
            util.contains("greeting: string"),
            "the ambient `*.txt` module from the tsconfig's env.d.ts:\n{util}"
        );
        assert!(
            !root.join("types-out").exists() && !root.join("dist/env.d.ts").exists(),
            "declarationDir is the outDir's, and an ambient file is not emitted"
        );
        assert!(
            !util.contains("sourceMappingURL"),
            "a twin names no map:\n{util}"
        );

        // A JavaScript package that publishes hand-written types: nothing to
        // emit, no failure.
        let root = scratch("pkg-dts-js");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"@x/plain-js","type":"module","types":"./dist/index.d.ts"}"#,
        )
        .unwrap();
        fs::write(root.join("src/index.js"), "export const a = 1;\n").unwrap();
        fs::write(
            root.join("src/index.d.ts"),
            "export declare const a: number;\n",
        )
        .unwrap();
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":"src/index.js","copy":["src/index.d.ts"]}}"#,
        )
        .unwrap();
        build_root(&root).await.expect("a JS package builds");
        assert!(root.join("dist/index.mjs").is_file() && root.join("dist/index.d.ts").is_file());

        // A module above the entries' common directory: its declaration
        // would land above outDir, so the build refuses and leaves nothing.
        let root = scratch("pkg-dts-outside");
        fs::create_dir_all(root.join("src/cli")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"@x/cli","type":"module"}"#,
        )
        .unwrap();
        fs::write(root.join("src/util.ts"), "export const u = 1;\n").unwrap();
        fs::write(
            root.join("src/cli/main.ts"),
            "export { u } from \"../util\";\n",
        )
        .unwrap();
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":{"cli/main":"src/cli/main.ts"},"dts":true}}"#,
        )
        .unwrap();
        let err = build_root(&root)
            .await
            .expect_err("a module outside the entries' directory");
        assert!(
            err.to_string().contains("`src/util.ts`")
                && err
                    .to_string()
                    .contains("outside the entries' common directory `src/cli`")
                || err
                    .to_string()
                    .contains("outside the entries' common directory src/cli"),
            "{err}"
        );
        assert!(
            !root.join("util.d.ts").exists(),
            "the stray declaration is removed"
        );
        assert!(
            root.join("dist/cli/main.mjs").is_file(),
            "the JS was written before"
        );
    }

    /// A list builds in order (the second with `clean: false` keeps the
    /// first's files), `copy` runs after each, an iife takes `globalName`,
    /// `minify` and `outputOptions.entryFileNames`, and the TS config form reads.
    #[tokio::test]
    async fn a_package_list_builds_in_order_and_an_iife_takes_its_name() {
        let root = package_fixture("pkg-list");
        fs::write(root.join("README.md"), "# pkg\n").unwrap();
        fs::write(root.join("src/types.d.ts"), "export type T = 1;\n").unwrap();
        fs::create_dir_all(root.join("docs/sub")).unwrap();
        fs::write(root.join("docs/a.md"), "a").unwrap();
        fs::write(root.join("docs/sub/b.md"), "b").unwrap();
        fs::write(root.join("stale.txt"), "x").unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join("dist/stale.js"), "old").unwrap();
        fs::write(
            root.join("oj.config.ts"),
            "const version: string = \"9.9.9\";\nexport default { package: [\n  { entry: \"src/index.ts\", define: { __PKG_VERSION__: JSON.stringify(version) }, copy: [\"README.md\", { from: \"src/types.d.ts\", to: \"dist/types\" }, { from: \"docs/**/*.md\", flatten: false }] },\n  { name: \"workerd\", entry: { \"index.workerd\": \"src/index.ts\" }, clean: false, platform: \"browser\", define: { __PKG_VERSION__: \"0\" } },\n] };\n",
        )
        .unwrap();
        build_root(&root).await.expect("package list build");
        assert!(
            !root.join("dist/stale.js").exists(),
            "the first build cleans"
        );
        assert!(
            root.join("dist/index.mjs").is_file(),
            "node platform: .mjs by default"
        );
        assert!(
            root.join("dist/index.workerd.js").is_file(),
            "browser platform: .js, and clean: false kept the first build"
        );
        assert_eq!(
            fs::read_to_string(root.join("dist/README.md")).unwrap(),
            "# pkg\n"
        );
        assert!(root.join("dist/types/types.d.ts").is_file());
        assert!(
            root.join("dist/a.md").is_file(),
            "a glob's file at the top goes under the destination"
        );
        assert!(
            root.join("dist/sub/b.md").is_file(),
            "flatten: false keeps the directories past the first"
        );
        let es = fs::read_to_string(root.join("dist/index.mjs")).unwrap();
        assert!(es.contains("\"9.9.9\""), "the TS config's value:\n{es}");

        // `--outDir` moves the bundle and the copies without a `to` with it;
        // an explicit `to` stays where it was written.
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions {
                out: Some(PathBuf::from("build")),
                ..Default::default()
            },
        )
        .await
        .expect("package list build under --outDir");
        for f in [
            "index.mjs",
            "index.workerd.js",
            "README.md",
            "a.md",
            "sub/b.md",
        ] {
            assert!(root.join("build").join(f).is_file(), "missing build/{f}");
        }
        assert!(root.join("dist/types/types.d.ts").is_file() && !root.join("build/types").exists());

        let root = scratch("pkg-iife");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"sign-in","type":"module"}"#,
        )
        .unwrap();
        fs::write(
            root.join("src/global.ts"),
            "const longVariableName = (a: number, b: number) => a + b;\n(globalThis as any).LovableID = { add: longVariableName };\n",
        )
        .unwrap();
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":{"entry":["src/global.ts"],"format":["iife"],"globalName":"LovableID","minify":true,"outputOptions":{"entryFileNames":"lovable.signin.js"},"dts":false,"target":false}}"#,
        )
        .unwrap();
        build_root(&root).await.expect("iife build");
        let js = fs::read_to_string(root.join("dist/lovable.signin.js")).unwrap();
        assert!(!js.contains("longVariableName"), "minified:\n{js}");
        assert!(!root.join("dist/global.iife.js").exists());
    }

    /// Plugins per build: `oj.plugins.mjs` beside the config serves every
    /// build that names none (a `\0` virtual module from resolveId/load, a
    /// `config()` hook's define), `plugins: "<file>"` runs that module instead
    /// (a resolveId swap of a relative import, a transform with
    /// addWatchFile, a generateBundle that reads the bundle's `moduleIds` and
    /// emits an asset by name), and `plugins: false` runs none.
    #[tokio::test]
    async fn package_plugins_come_from_the_default_module_the_one_named_or_none() {
        let root = package_fixture("pkg-plugins");
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(
            root.join("src/index.ts"),
            "import { grpc } from \"./grpc\";\nimport nodes from \"virtual:mark\";\nimport { tiny } from \"tiny\";\nexport const version = __PKG_VERSION__;\nexport const mark = nodes;\nexport const transport = grpc + tiny;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/grpc.ts"),
            "export const grpc = \"GRPC_REAL\";\n",
        )
        .unwrap();
        fs::write(
            root.join("src/grpc.unsupported.ts"),
            "export const grpc = \"GRPC_UNSUPPORTED\";\n",
        )
        .unwrap();
        fs::write(
            root.join("src/plain.ts"),
            "#!/usr/bin/env node\nexport const version = __PKG_VERSION__;\n",
        )
        .unwrap();
        fs::write(
            root.join("oj.plugins.mjs"),
            r#"export default [{
  name: "mark",
  config() { return { define: { __PKG_VERSION__: JSON.stringify("9.9.9") } }; },
  resolveId: (id) => (id === "virtual:mark" ? "\0virtual:mark" : null),
  load(id) { return id === "\0virtual:mark" ? "export default ['MARK_NODES'];" : null; },
}];
"#,
        )
        .unwrap();
        fs::write(
            root.join("build/oj.plugins.workerd.mjs"),
            r#"import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import shared from "../oj.plugins.mjs";
const unsupported = fileURLToPath(new URL("../src/grpc.unsupported.ts", import.meta.url));
export default [
  ...shared,
  { name: "grpc-unsupported", resolveId: (source) => (source === "./grpc" ? unsupported : null) },
  {
    name: "notices",
    transform(_code, id) {
      if (id.endsWith("/src/index.ts")) this.addWatchFile(id);
      return null;
    },
    generateBundle(_options, bundle) {
      const names = new Set();
      for (const chunk of Object.values(bundle)) {
        for (const id of chunk.moduleIds ?? []) {
          const at = id.lastIndexOf("/node_modules/");
          if (at < 0) continue;
          const dir = id.slice(0, at) + "/node_modules/" + id.slice(at + "/node_modules/".length).split("/")[0];
          const manifest = JSON.parse(readFileSync(dir + "/package.json", "utf8"));
          names.add(`${manifest.name}@${manifest.version}`);
        }
      }
      this.emitFile({ type: "asset", fileName: "THIRD_PARTY_NOTICES", source: [...names].sort().join("\n") + "\n" });
    },
  },
];
"#,
        )
        .unwrap();
        fs::write(
            root.join("oj.config.json"),
            r#"{"package":[
  {"name":"lib","entry":["src/index.ts"],"format":["cjs","esm"],"fixedExtension":false,"dts":false},
  {"name":"workerd","entry":{"index.workerd":"src/index.ts"},"format":"esm","fixedExtension":false,"dts":false,"clean":false,"plugins":"build/oj.plugins.workerd.mjs"},
  {"name":"bare","entry":{"plain":"src/plain.ts"},"format":"esm","fixedExtension":false,"dts":false,"clean":false,"plugins":false}
]}"#,
        )
        .unwrap();
        build_root(&root).await.expect("package list with plugins");

        for f in ["index.js", "index.cjs"] {
            let js = fs::read_to_string(root.join("dist").join(f)).unwrap();
            assert!(
                js.contains("MARK_NODES") && !js.contains("from \"virtual:mark\""),
                "{f}: the virtual module is inlined:\n{js}"
            );
            assert!(js.contains("\"9.9.9\""), "{f}: the config() define:\n{js}");
            assert!(
                js.contains("GRPC_REAL") && !js.contains("GRPC_UNSUPPORTED"),
                "{f}: the default module has no swap:\n{js}"
            );
        }
        let workerd = fs::read_to_string(root.join("dist/index.workerd.js")).unwrap();
        assert!(
            workerd.contains("GRPC_UNSUPPORTED") && !workerd.contains("GRPC_REAL"),
            "the named module's resolveId swaps ./grpc:\n{workerd}"
        );
        assert!(
            workerd.contains("MARK_NODES") && workerd.contains("\"9.9.9\""),
            "the shared plugins run there too:\n{workerd}"
        );
        let notices = fs::read_to_string(root.join("dist/THIRD_PARTY_NOTICES"))
            .expect("generateBundle's asset is written by its fileName");
        assert_eq!(
            notices, "tiny@1.0.0\n",
            "moduleIds name the bundled devDependency, not the external one"
        );
        let plain = fs::read_to_string(root.join("dist/plain.js")).unwrap();
        assert!(
            plain.contains("__PKG_VERSION__") && !plain.contains("9.9.9"),
            "`plugins: false` runs no plugin, the default module included:\n{plain}"
        );
        assert!(plain.starts_with("#!/usr/bin/env node\n"), "{plain}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(root.join("dist/plain.js"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o111,
                0o111,
                "a shebang entry is executable: {mode:o}"
            );
            let lib = fs::metadata(root.join("dist/index.js"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(lib & 0o111, 0, "the others are not: {lib:o}");
        }
        assert!(
            root.join("dist/index.js").is_file(),
            "the later builds kept the first's files (clean: false)"
        );
    }

    /// Vite's `bundleWorkerEntry`: a `?worker&inline` bundle is built under the
    /// app config, so an aliased import, `define` and the client `process.env`
    /// defines resolve the same way inside the worker as in the main bundle.
    #[tokio::test]
    async fn inline_worker_is_bundled_with_the_app_config() {
        let root = scratch("worker-inline-config");
        fs::create_dir_all(root.join("src/lib")).unwrap();
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("vite.config.mjs"),
            "import path from 'node:path';\n\
             export default { resolve: { alias: { '@': path.resolve(import.meta.dirname, 'src') } }, define: { __APP_VERSION__: '\"1.2.3\"' } };\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib/util.js"),
            "export const greet = (n) => 'hi ' + n;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/w.js"),
            "import { greet } from '@/lib/util';\n\
             self.postMessage(greet(__APP_VERSION__) + ':' + process.env.NODE_ENV + ':' + String(process.env.NOPE));\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.js"),
            "import W from './w.js?worker&inline';\nnew W().onmessage = (e) => { document.body.textContent = e.data; };\n",
        )
        .unwrap();
        fs::write(
            root.join("index.html"),
            r#"<html><body><script type="module" src="/src/main.js"></script></body></html>"#,
        )
        .unwrap();
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect("inline worker fixture should build");
        let mut code = String::new();
        for entry in fs::read_dir(root.join("dist/assets")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().is_some_and(|e| e == "js") {
                code.push_str(&fs::read_to_string(p).unwrap());
            }
        }
        assert!(
            !code.contains("@/lib"),
            "alias not resolved inside the inline worker:\n{code}"
        );
        assert!(
            !code.contains("__APP_VERSION__"),
            "define not applied inside the inline worker:\n{code}"
        );
        assert!(code.contains("1.2.3") && code.contains("hi "), "{code}");
        assert!(
            !code.contains("process.env"),
            "process.env defines missing inside the inline worker:\n{code}"
        );
    }

    /// Vite's `bundleWorkerEntry`: a `?worker` is its own bundle, so the app's
    /// import analysis never wraps the worker's `import()` in `__vitePreload`
    /// (which reaches for `document`), not even for a module the app shares,
    /// and the worker's lazy chunk is split off next to it.
    #[tokio::test]
    async fn worker_bundle_carries_no_document_helpers() {
        let root = scratch("worker-own-bundle");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("src/shared.js"),
            "export const load = () => import('./lazy.js');\n",
        )
        .unwrap();
        fs::write(root.join("src/lazy.js"), "export const v = 'lazy-value';\n").unwrap();
        fs::write(
            root.join("src/w.js"),
            "import { load } from './shared.js';\nself.onmessage = async () => self.postMessage((await load()).v);\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.js"),
            "import W from './w.js?worker';\nimport url from './w.js?worker&url';\nimport { load } from './shared.js';\n\
             load().then((m) => { document.body.textContent = m.v + url; new W(); });\n",
        )
        .unwrap();
        fs::write(
            root.join("index.html"),
            r#"<html><body><script type="module" src="/src/main.js"></script></body></html>"#,
        )
        .unwrap();
        // A module worker: Vite's default, "iife", inlines a worker's dynamic
        // imports (one chunk, no splitting).
        fs::write(
            root.join("vite.config.js"),
            "export default { worker: { format: \"es\" } };\n",
        )
        .unwrap();
        build(
            root.clone(),
            Some("production"),
            &tokio::runtime::Handle::current(),
            CliOptions::default(),
        )
        .await
        .expect("worker fixture should build");
        let assets: Vec<String> = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let read = |f: &str| fs::read_to_string(root.join("dist/assets").join(f)).unwrap();
        let workers: Vec<&String> = assets
            .iter()
            .filter(|f| f.starts_with("w-") && f.ends_with(".js"))
            .collect();
        assert_eq!(workers.len(), 1, "one bundle for both imports: {assets:?}");
        let worker = read(workers[0]);
        assert!(
            !worker.contains("__vitePreload") && !worker.contains("document"),
            "document-only helper in the worker:\n{worker}"
        );
        assert!(
            worker.contains("import("),
            "the worker keeps its lazy import:\n{worker}"
        );
        let main = read(
            assets
                .iter()
                .find(|f| f.starts_with("index-") && f.ends_with(".js"))
                .unwrap(),
        );
        assert!(
            main.contains(workers[0].as_str()),
            "the app points at the worker bundle:\n{main}"
        );
        assert!(
            assets
                .iter()
                .filter(|f| f.starts_with("lazy-") && f.ends_with(".js"))
                .any(|f| read(f).contains("lazy-value")),
            "the lazy chunk is emitted: {assets:?}"
        );
    }

    /// Two workers importing each other fail with Vite's cycle error instead of
    /// waiting on each other's bundle.
    // A worker that names itself (Vite: `self.location.href`, not a cycle).
    #[tokio::test]
    async fn a_worker_referencing_itself_is_self_location() {
        let root = scratch("worker-self");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("vite.config.js"),
            "export default { worker: { format: 'es' }, build: { minify: false } }",
        )
        .unwrap();
        fs::write(
            root.join("src/w.js"),
            "import me from './w.js?worker&url';\nconst again = new Worker(new URL('./w.js', import.meta.url), { type: 'module' });\nself.postMessage([me, again]);\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.js"),
            "import W from './w.js?worker';\nnew W();\n",
        )
        .unwrap();
        fs::write(
            root.join("index.html"),
            r#"<html><body><script type="module" src="/src/main.js"></script></body></html>"#,
        )
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            build(
                root.clone(),
                Some("production"),
                &tokio::runtime::Handle::current(),
                CliOptions::default(),
            ),
        )
        .await
        .expect("a self reference must not hang")
        .expect("a worker may name itself");
        let worker = fs::read_dir(root.join("dist/assets"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("w-") && n.ends_with(".js"))
            })
            .expect("the worker's chunk");
        let code = fs::read_to_string(worker).unwrap();
        // Both references (the `?worker&url` import and the `new URL()`,
        // which becomes that import) are the worker's own location.
        assert!(
            code.contains("self.location.href")
                && !code.contains("import.meta.url")
                && !code.contains("new URL("),
            "the self references resolve to self.location.href:\n{code}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn circular_worker_imports_fail() {
        let root = scratch("worker-cycle");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("src/a.js"),
            "import B from './b.js?worker';\nnew B();\n",
        )
        .unwrap();
        fs::write(
            root.join("src/b.js"),
            "import A from './a.js?worker';\nnew A();\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.js"),
            "import A from './a.js?worker';\nimport B from './b.js?worker';\nnew A(); new B();\n",
        )
        .unwrap();
        fs::write(
            root.join("index.html"),
            r#"<html><body><script type="module" src="/src/main.js"></script></body></html>"#,
        )
        .unwrap();
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            build(
                root.clone(),
                Some("production"),
                &tokio::runtime::Handle::current(),
                CliOptions::default(),
            ),
        )
        .await
        .expect("a worker cycle must fail, not hang")
        .expect_err("a worker cycle must fail the build");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Circular worker imports detected")
                && (msg.contains("src/a.js -> src/b.js -> src/a.js")
                    || msg.contains("src/b.js -> src/a.js -> src/b.js")),
            "{msg}"
        );
    }

    /// The plugin host of an SSR (and client-entry) build is told the real mode,
    /// so a plugin's `configResolved(config).mode` under `--mode staging` is
    /// "staging" as in Vite, not a hardcoded "production".
    #[tokio::test]
    async fn ssr_build_plugins_see_the_real_mode() {
        let root = scratch("ssr-plugin-mode");
        fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            root.join("vite.config.mjs"),
            "import fs from 'node:fs';\n\
             export default { plugins: [{ name: 'mode-probe', configResolved(c) { fs.writeFileSync(new URL('./mode.txt', import.meta.url), c.mode); } }] };\n",
        )
        .unwrap();
        fs::write(
            root.join("server.js"),
            "export const render = () => 'ok';\n",
        )
        .unwrap();
        let (config, app_env) = phase_inputs(&root, "staging");
        build_ssr(
            &root,
            &root.join("dist-ssr"),
            &[("server".to_string(), "server.js".to_string())],
            "staging",
            &config,
            &app_env,
            oj_config::Sourcemap::Off,
            &CliOptions::default(),
            &tokio::runtime::Handle::current(),
        )
        .await
        .expect("ssr build");
        let seen = fs::read_to_string(root.join("mode.txt")).expect("plugin configResolved ran");
        assert_eq!(seen.trim(), "staging");
    }

    // Vite's getChunkOriginalFileName: the facade module's id relative to
    // the root, for an entry and a dynamic entry alike.
    #[test]
    fn a_chunk_is_keyed_by_its_facade_relative_to_the_root() {
        let root = Path::new("/work/app");
        let key = |facade: &str| chunk_source_key(Some(facade), root);
        assert_eq!(
            key("/work/app/src/main.tsx").as_deref(),
            Some("src/main.tsx")
        );
        assert_eq!(
            key("/work/app/src/routes/a.tsx?tsr-split=component").as_deref(),
            Some("src/routes/a.tsx?tsr-split=component")
        );
        assert_eq!(
            key("/work/store/node_modules/dep/index.mjs").as_deref(),
            Some("../store/node_modules/dep/index.mjs")
        );
        assert_eq!(
            key("/elsewhere/x.js").as_deref(),
            Some("../../elsewhere/x.js")
        );
        assert_eq!(
            key("\0virtual:i18n-data/_eager/de").as_deref(),
            Some("virtual:i18n-data/_eager/de")
        );
        assert_eq!(chunk_source_key(None, root), None);
    }

    #[test]
    fn manifest_matches_vite_shape() {
        let mk = |key: &str,
                  name: &str,
                  file: &str,
                  src: Option<&str>,
                  is_entry: bool,
                  is_dyn: bool,
                  imports: Vec<&str>,
                  dyn_imports: Vec<&str>,
                  css: Vec<&str>| ManifestEntry {
            key: key.into(),
            name: name.into(),
            file: file.into(),
            src: src.map(str::to_string),
            is_entry,
            is_dynamic_entry: is_dyn,
            imports: imports.into_iter().map(str::to_string).collect(),
            dynamic_imports: dyn_imports.into_iter().map(str::to_string).collect(),
            css: css.into_iter().map(str::to_string).collect(),
            assets: vec![],
        };
        let m = build_manifest(
            &[
                mk(
                    "src/main.tsx",
                    "main",
                    "assets/main-abc123.js",
                    Some("src/main.tsx"),
                    true,
                    false,
                    vec!["assets/vendor-def456.js"],
                    vec!["assets/lazy-xyz.js"],
                    vec!["assets/style-99.css"],
                ),
                mk(
                    "_vendor-def456.js",
                    "vendor",
                    "assets/vendor-def456.js",
                    None,
                    false,
                    false,
                    vec![],
                    vec![],
                    vec![],
                ),
                mk(
                    "_lazy-xyz.js",
                    "lazy",
                    "assets/lazy-xyz.js",
                    None,
                    false,
                    true,
                    vec![],
                    vec![],
                    vec![],
                ),
            ],
            &[],
        );
        let row = &m["src/main.tsx"];
        assert_eq!(row["file"], "assets/main-abc123.js");
        assert_eq!(row["name"], "main");
        assert_eq!(row["src"], "src/main.tsx");
        assert_eq!(row["isEntry"], true);
        // imports/dynamicImports reference manifest KEYS, not output filenames.
        assert_eq!(row["imports"][0], "_vendor-def456.js");
        assert_eq!(row["dynamicImports"][0], "_lazy-xyz.js");
        assert_eq!(row["css"][0], "assets/style-99.css");
        // Non-entry chunk is present, keyed by _<filename>, with no src.
        assert_eq!(m["_vendor-def456.js"]["file"], "assets/vendor-def456.js");
        assert!(m["_vendor-def456.js"].get("src").is_none());
        // Dynamic entry is flagged.
        assert_eq!(m["_lazy-xyz.js"]["isDynamicEntry"], true);
    }

    /// A chunk's manifest `css` and `assets` are what the generateBundle
    /// hooks left in its Sets, when they left any; the sheets it takes over
    /// from a pure CSS chunk it imports follow, and the assets with them
    /// (the sheet's url() files), as css-post adds both to the importer's
    /// Sets before the manifest plugin reads them.
    #[test]
    fn chunk_sheets_list_what_the_hooks_left_then_the_inherited_sheets() {
        let chunk = rolldown_common::OutputChunk {
            name: "about".into(),
            is_entry: false,
            is_dynamic_entry: true,
            facade_module_id: None,
            module_ids: vec!["/app/src/routes/about.tsx".into()],
            exports: vec![],
            filename: "assets/about-abc12345.js".into(),
            modules: rolldown_common::Modules {
                keys: vec![],
                values: vec![],
            },
            imports: vec![],
            dynamic_imports: vec![],
            code: String::new(),
            map: None,
            sourcemap_filename: None,
            preliminary_filename: "assets/about-!~{001}~.js".into(),
        };
        let inherited = std::collections::HashMap::from([(
            "assets/about-!~{001}~.js".to_string(),
            vec!["assets/accent-abc12345.css".to_string()],
        )]);
        let inherited_assets = std::collections::HashMap::from([(
            "assets/about-!~{001}~.js".to_string(),
            vec!["assets/accent-dots-abc12345.svg".to_string()],
        )]);
        let own = ChunkSheets::new(vec![(
            PathBuf::from("/app/src/routes/about.tsx"),
            "assets/about-abc12345.css".to_string(),
        )])
        .with_inherited(inherited.clone())
        .with_inherited_assets(inherited_assets.clone())
        .with_assets(
            std::collections::HashMap::from([(
                "/app/src/routes/about.tsx".to_string(),
                vec!["assets/a.png".to_string(), "assets/b.png".to_string()],
            )]),
            vec![],
        );
        assert_eq!(
            own.of(&chunk),
            vec!["assets/about-abc12345.css", "assets/accent-abc12345.css"]
        );
        assert_eq!(
            own.assets_of(&chunk),
            vec![
                "assets/a.png",
                "assets/b.png",
                "assets/accent-dots-abc12345.svg"
            ]
        );
        // The hooks re-emitted the sheet under a new name (delete + add) and
        // swapped the assets' order.
        let left = own.with_chunk_metadata(std::collections::HashMap::from([(
            "assets/about-abc12345.js".to_string(),
            (
                vec!["assets/about-renamed.css".to_string()],
                vec!["assets/b.png".to_string(), "assets/a.png".to_string()],
            ),
        )]));
        assert_eq!(
            left.of(&chunk),
            vec!["assets/about-renamed.css", "assets/accent-abc12345.css"]
        );
        assert_eq!(
            left.assets_of(&chunk),
            vec![
                "assets/b.png",
                "assets/a.png",
                "assets/accent-dots-abc12345.svg"
            ]
        );
        // Sets the hooks emptied leave the records' own.
        let emptied = ChunkSheets::new(vec![])
            .with_inherited(inherited)
            .with_inherited_assets(inherited_assets)
            .with_chunk_metadata(std::collections::HashMap::from([(
                "assets/about-abc12345.js".to_string(),
                (vec![], vec![]),
            )]));
        assert_eq!(emptied.of(&chunk), vec!["assets/accent-abc12345.css"]);
        assert_eq!(
            emptied.assets_of(&chunk),
            vec!["assets/accent-dots-abc12345.svg"]
        );
    }

    /// Vite names an emitted asset's original file `path.relative(root,
    /// file)`: inside the root a plain relative path, outside it one that
    /// climbs; a relative name is kept.
    #[test]
    fn root_relative_climbs_out_of_the_root_as_vites_path_relative_does() {
        let root = Path::new("/w/app");
        assert_eq!(root_relative(root, "/w/app/src/a.png"), "src/a.png");
        assert_eq!(
            root_relative(root, "/w/store/pkg/files/f.woff2"),
            "../store/pkg/files/f.woff2"
        );
        assert_eq!(root_relative(root, "/other/f.woff2"), "../../other/f.woff2");
        assert_eq!(root_relative(root, "src/b.png"), "src/b.png");
    }

    #[test]
    fn manifest_asset_rows_are_keyed_by_source_and_chunks_list_assets() {
        let root = scratch("manifest-css-rows");
        let mut rows: Vec<ManifestAsset> = Vec::new();
        let src = root.join("src/style.css").display().to_string();
        push_css_manifest_row(&mut rows, &root, &src, "assets/main-abc.css");
        // The same source twice (two chunks sharing a stylesheet) is one row.
        push_css_manifest_row(
            &mut rows,
            &root,
            &format!("{src}?inline"),
            "assets/main-abc.css",
        );
        // CSS without a file under root falls back to `_<basename>`.
        push_css_manifest_row(
            &mut rows,
            &root,
            "/elsewhere/__plugin_css__",
            "assets/gen-1.css",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, "src/style.css");
        assert_eq!(rows[1].key, "_gen-1.css");
        // A CSS entry's sheet, naming a file by url(): its row lists the
        // file under `assets`, after the fields rolldown's manifest writes.
        rows.push(ManifestAsset {
            key: "theme.css".into(),
            file: "assets/theme-7.css".into(),
            name: Some("theme".into()),
            names: vec!["theme.css".into()],
            is_entry: true,
            src: None,
            assets: vec!["assets/mark-1.svg".into()],
        });
        let m = build_manifest(
            &[ManifestEntry {
                key: "src/main.ts".into(),
                name: "main".into(),
                file: "assets/main-1.js".into(),
                src: Some("src/main.ts".into()),
                is_entry: true,
                is_dynamic_entry: false,
                imports: vec![],
                dynamic_imports: vec![],
                css: vec!["assets/main-abc.css".into()],
                assets: vec!["assets/big-9.png".into()],
            }],
            &rows,
        );
        assert_eq!(m["src/main.ts"]["assets"][0], "assets/big-9.png");
        assert_eq!(m["src/style.css"]["file"], "assets/main-abc.css");
        assert_eq!(m["src/style.css"]["src"], "src/style.css");
        // rolldown's manifest names only a CSS entry's sheet.
        assert!(m["src/style.css"].get("name").is_none());
        assert!(m["src/style.css"].get("isEntry").is_none());
        assert!(m["src/style.css"].get("assets").is_none());
        assert_eq!(m["_gen-1.css"]["file"], "assets/gen-1.css");
        assert_eq!(
            m["theme.css"]["assets"],
            serde_json::json!(["assets/mark-1.svg"])
        );
        let keys: Vec<&String> = m["theme.css"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["file", "name", "names", "src", "isEntry", "assets"]);
    }

    /// Vite's bundleWorkerEntry hands rolldown `true` under oxc, `'dce-only'`
    /// under `false`, and nothing under esbuild (rolldown's default, dead
    /// code elimination alone; esbuild's own renderChunk minifies the chunk
    /// when the worker's plugins carry it).
    #[test]
    fn a_worker_bundles_minify_follows_vites_worker_entry() {
        assert!(matches!(
            worker_minify(oj_config::Minifier::Oxc),
            RawMinifyOptions::Bool(true)
        ));
        assert!(matches!(
            worker_minify(oj_config::Minifier::Esbuild),
            RawMinifyOptions::DeadCodeEliminationOnly
        ));
        assert!(matches!(
            worker_minify(oj_config::Minifier::Off),
            RawMinifyOptions::DeadCodeEliminationOnly
        ));
    }

    /// A hook that emits an asset's bytes again under another original file
    /// name (a Worker plugin's module file beside the `?url` import of it):
    /// rolldown dedupes the two into one asset carrying both names, the
    /// original ones sorted; and a binary source a hook hands back in the
    /// lookup's marker form is the bytes, not the marker's text.
    #[test]
    fn a_hooks_asset_entry_merges_its_names_and_decodes_its_bytes() {
        use rolldown_common::{Output, OutputAsset, StrOrBytes};
        let bytes = vec![0u8, 0x9f, 1, 0x80];
        let mut bundle = vec![Output::Asset(Arc::new(OutputAsset {
            names: vec!["mul.wasm".into()],
            original_file_names: vec!["src/mul.wasm".into()],
            filename: "assets/mul-abc12345.wasm".into(),
            source: StrOrBytes::Bytes(bytes.clone()),
        }))];
        let json = serde_json::json!({
            "assets/mul-abc12345.wasm": {
                "type": "asset",
                "fileName": "assets/mul-abc12345.wasm",
                "names": ["mul.wasm"],
                "originalFileNames": ["/abs/src/mul.wasm", "src/mul.wasm"],
                "source": format!("\u{0}base64:{}", b64(&bytes)),
            },
            "assets/raw-ffffffff.bin": {
                "type": "asset",
                "fileName": "assets/raw-ffffffff.bin",
                "names": ["raw.bin"],
                "originalFileNames": [],
                "source": format!("\u{0}base64:{}", b64(&[0xff, 0, 7])),
            },
        })
        .to_string();
        apply_bundle_mutations_except(&mut bundle, &json, |_| false).unwrap();
        let assets: Vec<&OutputAsset> = bundle
            .iter()
            .filter_map(|out| match out {
                Output::Asset(a) => Some(a.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(assets.len(), 2);
        let merged = assets
            .iter()
            .find(|a| a.filename.as_str() == "assets/mul-abc12345.wasm")
            .unwrap();
        assert_eq!(merged.names, ["mul.wasm"]);
        assert_eq!(
            merged.original_file_names,
            ["/abs/src/mul.wasm", "src/mul.wasm"]
        );
        assert_eq!(merged.source.as_bytes(), bytes.as_slice());
        let added = assets
            .iter()
            .find(|a| a.filename.as_str() == "assets/raw-ffffffff.bin")
            .unwrap();
        assert_eq!(added.source.as_bytes(), &[0xff, 0, 7]);
    }

    /// The manifest keeps a row under every original file name of an
    /// emitted asset, each naming the first (sorted) as its `src`, as
    /// rolldown's manifest lists a deduped asset: the emitter's own
    /// root-relative name beside the absolute one a Worker plugin gave it.
    #[test]
    fn a_deduped_assets_manifest_rows_name_the_first_original_as_src() {
        let root = scratch("manifest-asset-origins");
        let source = root.join("src/wasm/mul.wasm");
        let abs = source.to_string_lossy().replace('\\', "/");
        let file = "assets/mul-abc12345.wasm".to_string();
        let sheets = ChunkSheets::new(Vec::new())
            .with_assets(Default::default(), vec![(source.clone(), file.clone())])
            .with_asset_origins([(file.clone(), vec![abs.clone()])].into_iter().collect());
        let m = vite_manifest(&[], &root, &sheets);
        assert_eq!(m[&abs]["file"], file);
        assert_eq!(m[&abs]["src"], abs);
        assert_eq!(m["src/wasm/mul.wasm"]["file"], file);
        assert_eq!(m["src/wasm/mul.wasm"]["src"], abs);
        // Without another name, the row's `src` is its own key.
        let own = ChunkSheets::new(Vec::new())
            .with_assets(Default::default(), vec![(source, file.clone())]);
        let m = vite_manifest(&[], &root, &own);
        assert_eq!(m["src/wasm/mul.wasm"]["src"], "src/wasm/mul.wasm");
        assert!(m.get(&abs).is_none());
    }

    /// Vite's loadEnv refuses `--mode local`: the mode names the
    /// `.env.local` files. The build fails before the config loads.
    #[test]
    fn mode_local_is_refused_with_vites_message() {
        let dir = tempfile::tempdir().unwrap();
        let err = load_build_config(dir.path(), Some("local"), &CliOptions::default())
            .expect_err("refused")
            .to_string();
        assert!(
            err.contains("\"local\" cannot be used as a mode name"),
            "{err}"
        );
        assert!(load_build_config(dir.path(), Some("staging"), &CliOptions::default()).is_ok());
    }

    #[test]
    fn the_command_line_is_the_inline_config_the_config_hooks_see() {
        // Vite's cli.ts: `base` at the top, the build flags under `build`,
        // `--sourcemap` a boolean when it reads so, a bare `--manifest` true,
        // `--minify false` the string cac read; a flag not given is absent
        // (undefined), so the file's own value stands.
        let cli = CliOptions {
            out: Some(PathBuf::from("/tmp/out")),
            base: Some("/app/".into()),
            sourcemap: Some("true".into()),
            minify: Some("false".into()),
            manifest: Some("true".into()),
            ssr_manifest: Some("ssr.json".into()),
            ssr: Some("src/entry-server.ts".into()),
            empty_out_dir: Some(true),
            mode: Some("staging".into()),
            ..Default::default()
        };
        assert_eq!(
            cli.inline_config(),
            serde_json::json!({
                "base": "/app/",
                "mode": "staging",
                "build": {
                    "outDir": "/tmp/out",
                    "ssr": "src/entry-server.ts",
                    "sourcemap": true,
                    "minify": "false",
                    "manifest": true,
                    "ssrManifest": "ssr.json",
                    "emptyOutDir": true,
                },
            })
        );
        assert_eq!(
            CliOptions::default().inline_config(),
            serde_json::json!({ "build": {} }),
            "no flags: Vite's inline config still carries an empty build block"
        );
    }

    #[test]
    fn cli_flags_keep_the_strings_cac_leaves() {
        // cli.ts converts `--sourcemap` alone (cleanGlobalCLIOptions);
        // `--manifest false`, `--ssrManifest false` and `--ssr false` reach
        // the config as the string `"false"`: a manifest named `false`, an
        // SSR entry `false`. build.ts turns `minify: "false"` off after the
        // hooks saw the string.
        let cli = CliOptions {
            sourcemap: Some("false".into()),
            minify: Some("false".into()),
            manifest: Some("false".into()),
            ssr_manifest: Some("false".into()),
            ssr: Some("false".into()),
            ..Default::default()
        };
        assert_eq!(
            cli.inline_config(),
            serde_json::json!({
                "build": {
                    "ssr": "false",
                    "sourcemap": false,
                    "minify": "false",
                    "manifest": "false",
                    "ssrManifest": "false",
                },
            })
        );
        let mut config = oj_config::OjConfig::default();
        apply_cli_options(&mut config, &cli);
        assert_eq!(
            oj_config::build_manifest_name(&config).as_deref(),
            Some("false"),
            "Vite writes a manifest named `false`"
        );
        assert_eq!(
            oj_config::ssr_manifest_name(&config).as_deref(),
            Some("false")
        );
        assert!(!oj_config::build_minify(&config));
        assert_eq!(
            oj_config::build_sourcemap(&config),
            oj_config::Sourcemap::Off
        );
        assert_eq!(
            oj_config::build_ssr_entry(&config),
            Ok(Some("false".to_string()))
        );
        // A bare `--ssr` (clap's `true`) is `build.ssr: true`: every input.
        let mut config = oj_config::OjConfig {
            build: Some(oj_config::BuildConfig {
                rollup_options: Some(serde_json::json!({
                    "input": { "a": "src/a.js", "b": "src/b.js" }
                })),
                ..Default::default()
            }),
            ..Default::default()
        };
        apply_cli_options(
            &mut config,
            &CliOptions {
                ssr: Some("true".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            oj_config::build_ssr_entries(&config),
            Ok(Some(vec![
                ("a".to_string(), "src/a.js".to_string()),
                ("b".to_string(), "src/b.js".to_string()),
            ]))
        );
        // `--ssr <entry>` is that entry, named by its stem, over the config's.
        apply_cli_options(
            &mut config,
            &CliOptions {
                ssr: Some("src/entry-server.js".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            oj_config::build_ssr_entries(&config),
            Ok(Some(vec![(
                "entry-server".to_string(),
                "src/entry-server.js".to_string()
            )]))
        );
    }

    #[test]
    fn terser_is_warned_about_and_oxc_minifies() {
        let config = oj_config::OjConfig {
            build: Some(oj_config::BuildConfig {
                minify: Some(oj_config::BoolOrString::Str("terser".into())),
                ..Default::default()
            }),
            ..Default::default()
        };
        take_build_warnings();
        warn_unsupported_build_options(&config);
        let warnings = take_build_warnings();
        assert_eq!(warnings, vec![terser_warning().to_string()]);
        assert!(warnings[0].starts_with("oj build: (!) build.minify: \"terser\" is not supported"));
        assert!(warnings[0].contains("minified with oxc"));
        assert_eq!(oj_config::build_minifier(&config), oj_config::Minifier::Oxc);
        assert!(oj_config::build_minify(&config));
    }

    #[test]
    fn public_files_overwrite_stale_copies_in_out_dir() {
        // Vite's copyDir runs at renderStart with `fs.copyFileSync`: a stale
        // `dist/robots.txt` an `emptyOutDir: false` build kept is replaced.
        let dir = scratch("public-overwrite");
        fs::create_dir_all(dir.join("public/nested")).unwrap();
        fs::create_dir_all(dir.join("dist")).unwrap();
        fs::write(dir.join("public/robots.txt"), "fresh").unwrap();
        fs::write(dir.join("public/nested/a.txt"), "a").unwrap();
        fs::write(dir.join("dist/robots.txt"), "stale").unwrap();
        copy_public_dir(&dir.join("public"), &dir.join("dist")).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("dist/robots.txt")).unwrap(),
            "fresh"
        );
        assert_eq!(
            fs::read_to_string(dir.join("dist/nested/a.txt")).unwrap(),
            "a"
        );
        // `copyPublicDir: false` copies nothing; a publicDir inside outDir
        // is warned about, as prepareOutDir does.
        let config: oj_config::OjConfig =
            serde_json::from_str(r#"{"build":{"copyPublicDir":false}}"#).unwrap();
        fs::write(dir.join("public/robots.txt"), "newer").unwrap();
        copy_public_into(&dir, &config, &dir.join("dist")).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("dist/robots.txt")).unwrap(),
            "fresh"
        );
        take_build_warnings();
        let config: oj_config::OjConfig =
            serde_json::from_str(r#"{"publicDir":"dist/public"}"#).unwrap();
        fs::create_dir_all(dir.join("dist/public")).unwrap();
        copy_public_into(&dir, &config, &dir.join("dist")).unwrap();
        assert!(take_build_warnings()
            .iter()
            .any(|w| w.contains("are not separate folders")));
    }

    #[test]
    fn base_is_url_normalized() {
        // config.ts resolveBaseUrl: `new URL(base, "http://vite.dev").pathname`
        // for a path base; an external URL is kept as written.
        take_build_warnings();
        assert_eq!(normalize_base("/sp ace/../b/"), "/b/");
        assert_eq!(normalize_base("/a b/c"), "/a%20b/c/");
        assert_eq!(normalize_base("/a//b/./"), "/a//b/");
        assert_eq!(normalize_base("app"), "/app/");
        assert_eq!(normalize_base("/caf%C3%A9/"), "/caf%C3%A9/");
        assert_eq!(normalize_base("/café/"), "/caf%C3%A9/");
        assert_eq!(normalize_base("/x/.."), "/");
        assert_eq!(normalize_base("/q?y=1"), "/q/");
        assert_eq!(
            normalize_base("https://cdn.example.com/sp ace/../x/"),
            "https://cdn.example.com/sp ace/../x/"
        );
        assert_eq!(
            normalize_base("//cdn.example.com/x"),
            "//cdn.example.com/x/"
        );
        assert_eq!(decoded_base("/caf%C3%A9/").unwrap(), "/café/");
    }

    #[test]
    fn ssr_manifest_keys_are_node_relative_paths() {
        let root = Path::new("/app");
        assert_eq!(ssr_manifest_key(root, "/app/src/a.js"), "src/a.js");
        assert_eq!(ssr_manifest_key(root, "/app/index.html"), "index.html");
        assert_eq!(
            ssr_manifest_key(root, "/app/index.html?html-proxy&index=1.js"),
            "index.html?html-proxy&index=1.js"
        );
        assert_eq!(ssr_manifest_key(root, "/other/x.js"), "../other/x.js");
        assert_eq!(ssr_manifest_key(root, "/app"), "");
        assert_eq!(
            ssr_manifest_key(root, "\0vite/preload-helper.js"),
            "\0vite/preload-helper.js"
        );
        assert_eq!(
            serde_json::to_string(&"\0vite/x.js").unwrap(),
            "\"\\u0000vite/x.js\"",
            "the key is written as JSON.stringify writes it"
        );
    }

    #[test]
    fn cli_options_layer_over_the_loaded_config() {
        // Vite's cac: a bare `--manifest` is `true`; any value given stays
        // a string (`--sourcemap inline`, `--manifest m.json`, `--minify
        // false`).
        assert!(matches!(
            cli_bool_or_str("true"),
            oj_config::BoolOrString::Bool(true)
        ));
        assert!(
            matches!(cli_bool_or_str("false"), oj_config::BoolOrString::Str(s) if s == "false")
        );
        assert!(
            matches!(cli_bool_or_str("inline"), oj_config::BoolOrString::Str(s) if s == "inline")
        );
        let cli = CliOptions {
            out: Some(PathBuf::from("build-out")),
            base: Some("/app/".into()),
            assets_dir: Some("static".into()),
            assets_inline_limit: Some(10),
            sourcemap: Some("hidden".into()),
            minify: Some("false".into()),
            manifest: Some("true".into()),
            ssr_manifest: Some("ssr.json".into()),
            empty_out_dir: Some(true),
            ..Default::default()
        };
        let mut config = oj_config::OjConfig {
            base: Some("/from-config/".into()),
            build: Some(oj_config::BuildConfig {
                out_dir: Some("dist".into()),
                minify: Some(oj_config::BoolOrString::Bool(true)),
                ..Default::default()
            }),
            ..Default::default()
        };
        apply_cli_options(&mut config, &cli);
        assert_eq!(config.base.as_deref(), Some("/app/"));
        let b = config.build.as_ref().unwrap();
        assert_eq!(b.out_dir.as_deref(), Some("build-out"));
        assert_eq!(b.assets_inline_limit, Some(10));
        assert_eq!(b.empty_out_dir, Some(true));
        assert!(
            !oj_config::build_minify(&config),
            "--minify false wins over the config's true"
        );
        assert!(
            !oj_config::build_css_minify(&config, false),
            "cssMinify follows minify"
        );
        assert_eq!(
            oj_config::build_sourcemap(&config),
            oj_config::Sourcemap::Hidden
        );
        assert_eq!(oj_config::build_assets_dir(&config), "static");
        assert_eq!(
            oj_config::build_manifest_name(&config).as_deref(),
            Some(".vite/manifest.json")
        );
        assert_eq!(
            oj_config::ssr_manifest_name(&config).as_deref(),
            Some("ssr.json")
        );
    }

    #[test]
    fn rollup_output_options_are_forwarded() {
        let ro = serde_json::json!({
            "treeshake": false,
            "output": {
                "format": "iife", "name": "App", "extend": true,
                "banner": "/* b */", "footer": "/* f */", "intro": "i;", "outro": "o;",
                "globals": { "react": "React" }, "paths": { "react": "https://esm.sh/react" },
                "entryFileNames": "__oj_fn__"
            }
        });
        let ov = ro_output_overrides(Some(&ro));
        assert!(matches!(ov.format, Some(OutputFormat::Iife)));
        assert_eq!(ov.name.as_deref(), Some("App"));
        assert_eq!(ov.extend, Some(true));
        assert_eq!(ov.banner.as_deref(), Some("/* b */"));
        assert_eq!(ov.footer.as_deref(), Some("/* f */"));
        assert_eq!(ov.intro.as_deref(), Some("i;"));
        assert_eq!(ov.outro.as_deref(), Some("o;"));
        assert_eq!(ov.globals.as_ref().unwrap()["react"], "React");
        assert_eq!(ov.paths.as_ref().unwrap()["react"], "https://esm.sh/react");
        assert!(
            ov.inline_dynamic_imports,
            "iife implies a single chunk (Vite: codeSplitting false)"
        );
        assert!(matches!(
            ro_treeshake(Some(&ro)),
            rolldown_common::TreeshakeOptions::Boolean(false)
        ));

        // es stays rolldown's default; `inlineDynamicImports` and `codeSplitting: false` both fold chunks.
        let es = serde_json::json!({ "output": [{ "format": "es", "inlineDynamicImports": true }, { "format": "cjs" }] });
        let ov = ro_output_overrides(Some(&es));
        assert!(ov.format.is_none());
        assert!(ov.inline_dynamic_imports);
        let cs = serde_json::json!({ "output": { "codeSplitting": false } });
        assert!(ro_output_overrides(Some(&cs)).inline_dynamic_imports);
        assert!(!ro_output_overrides(None).inline_dynamic_imports);
        assert!(matches!(
            ro_treeshake(None),
            rolldown_common::TreeshakeOptions::Option(_)
        ));
    }

    /// The output keys Vite spreads into rolldown's options that oj forwards
    /// since the parity review: the sourcemap family (and rolldown's
    /// `/node_modules/` ignore-list default), hash characters, exports,
    /// `minify`/`comments` overrides, a treeshake object; an unknown key warns.
    /// Vite's wasm helper reads the file beside the chunk in a server
    /// bundle (`compileFromFile`) and fetches it in a browser's.
    #[test]
    fn the_wasm_helper_reads_the_file_on_the_server_and_fetches_it_in_the_browser() {
        let browser = wasm_helper_js(false);
        assert!(browser.contains(
            "const compileFromUrl = async (url) => {\n\tconst response = await fetch(url);"
        ));
        assert!(!browser.contains("node:fs/promises"));
        let server = wasm_helper_js(true);
        assert!(server.contains("const compileFromUrl = async (fileUrlString) => {\n\tconst { readFile } = await import(\"node:fs/promises\");"));
        assert!(server.contains("/** #__KEEP__ */\n\t\timport.meta.url"));
        assert!(!server.contains("fetch(url)"));
        for text in [&browser, &server] {
            assert!(text.starts_with("\nconst wasmCompileOptions = {\"builtins\":[\"js-string\"]"));
            assert!(text.contains("\nexport const compileWasm = async (url) => {"));
            assert!(text.contains("\nexport const initWasm = async (url, opts = {}) => {"));
        }
    }

    #[test]
    fn output_minify_sub_options_are_read_as_rolldowns_binding_reads_them() {
        let v = serde_json::json!({
            "mangle": { "toplevel": false, "keepNames": true, "reserved": ["$", "jQuery"] },
            "compress": {
                "target": "es2020", "dropConsole": true, "dropDebugger": false,
                "joinVars": false, "sequences": true, "unused": "keep_assign",
                "keepNames": { "function": true, "class": false },
                "dropLabels": ["DEV"], "maxIterations": 3
            },
            "codegen": { "removeWhitespace": false, "asciiOnly": true }
        });
        let RawMinifyOptions::Object(d) = ro_output_minify(Some(&v), rolldown_minify(true)) else {
            panic!("an object");
        };
        let mangle = d.mangle.expect("mangle on");
        assert_eq!(mangle.top_level, Some(false));
        let keep = mangle.keep_names.expect("keepNames");
        assert!(keep.function && keep.class);
        let reserved = mangle.reserved.expect("reserved");
        assert!(reserved.contains("$") && reserved.contains("jQuery") && reserved.len() == 2);
        let compress = d.compress.expect("compress on");
        assert!(compress.target.is_some());
        assert_eq!(compress.drop_console, Some(true));
        assert_eq!(compress.drop_debugger, Some(false));
        assert_eq!(compress.join_vars, Some(false));
        assert_eq!(compress.sequences, Some(true));
        assert!(matches!(
            compress.unused,
            Some(oxc_minifier::CompressOptionsUnused::KeepAssign)
        ));
        let keep = compress.keep_names.expect("keepNames");
        assert!(keep.function && !keep.class);
        assert_eq!(compress.drop_labels.expect("dropLabels").len(), 1);
        assert_eq!(compress.max_iterations, Some(3));
        assert!(compress.treeshake.is_none());
        assert!(!d.remove_whitespace);
        assert!(d.ascii_only);
        assert!(take_build_warnings().is_empty());

        // `codegen: false` alone keeps the whitespace without escaping;
        // `compress: true` is rolldown's default compress; a bad target and
        // the unsupported keys warn and are dropped.
        let v = serde_json::json!({
            "mangle": true, "compress": { "target": "es1999", "treeshake": {} },
            "codegen": false, "mangleProps": {}
        });
        let RawMinifyOptions::Object(d) = ro_output_minify(Some(&v), rolldown_minify(true)) else {
            panic!("an object");
        };
        assert!(d.mangle.is_some() && !d.remove_whitespace && !d.ascii_only);
        let compress = d.compress.expect("compress on");
        assert!(compress.target.is_none());
        let warnings = take_build_warnings().join("\n");
        assert!(warnings.contains("minify.compress.target"), "{warnings}");
        assert!(warnings.contains("minify.compress.treeshake"), "{warnings}");
        assert!(warnings.contains("minify.mangleProps"), "{warnings}");

        // Under `build.minify: "esbuild"` Vite hands rolldown `false`, and
        // an `output.minify: true` still turns rolldown's minifier on.
        assert!(matches!(
            ro_output_minify(
                Some(&serde_json::json!(true)),
                RawMinifyOptions::Bool(false)
            ),
            RawMinifyOptions::Bool(true)
        ));
    }

    #[test]
    fn output_sourcemap_hash_minify_and_comments_options_are_forwarded() {
        let _ = take_build_warnings();
        let default = ro_sourcemap_options(None);
        let ignore = default
            .ignore_list
            .expect("rolldown's /node_modules/ default");
        assert!(ignore.exec_static("../node_modules/dep/index.js"));
        assert!(!ignore.exec_static("../src/main.js"));
        assert_eq!(default.debug_ids, None);

        let ro = serde_json::json!({
            "treeshake": { "moduleSideEffects": false, "annotations": false },
            "output": {
                "sourcemapIgnoreList": false, "sourcemapDebugIds": true,
                "sourcemapBaseUrl": "https://maps.example.com/", "sourcemapExcludeSources": true,
                "sourcemapPathTransform": "__oj_fn__",
                "hashCharacters": "hex", "exports": "named", "externalLiveBindings": false,
                "keepNames": true, "minify": { "mangle": false }, "comments": { "legal": true },
                "minifyInternalExports": false
            }
        });
        let sm = ro_sourcemap_options(Some(&ro));
        assert!(matches!(
            sm.ignore_list,
            Some(rolldown_common::SourceMapIgnoreList::Boolean(false))
        ));
        assert_eq!(sm.debug_ids, Some(true));
        assert_eq!(sm.base_url.as_deref(), Some("https://maps.example.com/"));
        assert_eq!(sm.exclude_sources, Some(true));
        let ov = ro_output_overrides(Some(&ro));
        assert!(matches!(
            ov.hash_characters,
            Some(rolldown_common::HashCharacters::Hex)
        ));
        assert!(matches!(
            ov.exports,
            Some(rolldown_common::OutputExports::Named)
        ));
        assert_eq!(ov.external_live_bindings, Some(false));
        assert_eq!(ov.keep_names, Some(true));
        let warnings = take_build_warnings().join("\n");
        assert!(
            warnings.contains("output.sourcemapPathTransform is a function"),
            "{warnings}"
        );
        assert!(
            warnings.contains("output.minifyInternalExports is not supported"),
            "{warnings}"
        );
        assert!(
            !warnings.contains("output.hashCharacters is not supported"),
            "{warnings}"
        );

        // `output.minify`: an object replaces the build's boolean, its
        // `mangle: false` off and the rest on; a boolean replaces it outright.
        match ro_output_minify(ov.minify.as_ref(), rolldown_minify(true)) {
            RawMinifyOptions::Object(detailed) => {
                assert!(detailed.mangle.is_none());
                assert!(detailed.compress.is_some());
                assert!(detailed.remove_whitespace);
            }
            other => panic!("{other:?}"),
        }
        // Over the ES library's object it merges key by key: the library's
        // `codegen: false` stays when the user's object says nothing of it.
        let lib = RawMinifyOptions::Object(rolldown_common::RawMinifyOptionsDetailed {
            mangle: Some(Default::default()),
            mangle_properties: None,
            compress: Some(Default::default()),
            remove_whitespace: false,
            ascii_only: false,
        });
        match ro_output_minify(ov.minify.as_ref(), lib) {
            RawMinifyOptions::Object(detailed) => {
                assert!(detailed.mangle.is_none());
                assert!(detailed.compress.is_some());
                assert!(!detailed.remove_whitespace);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            ro_output_minify(Some(&serde_json::json!("dce-only")), rolldown_minify(true)),
            RawMinifyOptions::DeadCodeEliminationOnly
        ));
        assert!(matches!(
            ro_output_minify(Some(&serde_json::json!(false)), rolldown_minify(true)),
            RawMinifyOptions::Bool(false)
        ));
        assert!(matches!(
            ro_output_minify(None, rolldown_minify(false)),
            RawMinifyOptions::DeadCodeEliminationOnly
        ));
        // `output.comments`: an object overrides Vite's defaults key by key, a
        // boolean all three.
        let comments = vite_output_comments_with(true, false, ov.comments.as_ref());
        assert!(comments.legal && !comments.annotation && !comments.jsdoc);
        let all = vite_output_comments_with(true, false, Some(&serde_json::json!(true)));
        assert!(all.legal && all.annotation && all.jsdoc);
        let es_lib = vite_output_comments_with(true, true, None);
        assert!(!es_lib.legal && es_lib.annotation && !es_lib.jsdoc);

        match ro_treeshake(Some(&ro)) {
            rolldown_common::TreeshakeOptions::Option(inner) => {
                assert!(matches!(
                    inner.module_side_effects,
                    rolldown_common::ModuleSideEffects::Boolean(false)
                ));
                assert_eq!(inner.annotations, Some(false));
            }
            other => panic!("{other:?}"),
        }
    }

    /// A chunk's inline map is read off rolldown's comment
    /// (`;charset=utf-8;base64,`) and Vite's (`;base64,`) alike; a file
    /// comment is none.
    #[test]
    fn inline_sourcemaps_decode_from_either_data_url_form() {
        let map = r#"{"version":3,"sources":["a.js"],"names":[],"mappings":"AAAA"}"#;
        let encoded = b64(map.as_bytes());
        let rolldown = format!(
            "x;\n//# sourceMappingURL=data:application/json;charset=utf-8;base64,{encoded}"
        );
        let (at, decoded) = inline_sourcemap(&rolldown).unwrap();
        assert_eq!(at, 3);
        assert_eq!(decoded, map);
        let vite = format!("x;\n{INLINE_SOURCEMAP_COMMENT}{encoded}\n");
        assert_eq!(inline_sourcemap(&vite).unwrap().1, map);
        assert!(inline_sourcemap("x;\n//# sourceMappingURL=x.js.map").is_none());
    }

    #[test]
    fn code_splitting_groups_reach_rolldown_under_either_name() {
        // Vite 8 documents rolldown's groups as `output.codeSplitting`; the SPA
        // build read only the earlier `advancedChunks` spelling and silently
        // left the app's vendor groups unapplied.
        let group_of = |ro: serde_json::Value| match manual_chunks(Some(&ro), Path::new("/app")) {
            Some(rolldown_common::CodeSplittingMode::Advanced(m)) => m
                .groups
                .unwrap()
                .into_iter()
                .map(|g| match g.name {
                    rolldown_common::MatchGroupName::Static(s) => s,
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>(),
            other => panic!("expected groups, got {}", other.is_some()),
        };
        let groups = serde_json::json!({ "groups": [{ "name": "vendor-react", "test": { "__oj_regex__": "node_modules[\\\\/](react|react-dom|scheduler)[\\\\/]" } }] });
        assert_eq!(
            group_of(serde_json::json!({ "output": { "codeSplitting": groups } })),
            ["vendor-react"]
        );
        // A RegExp's flags cross with it: `/vendor/i` matches `VENDOR`.
        let flagged = serde_json::json!({ "output": { "codeSplitting": { "groups": [
            { "name": "v", "test": { "__oj_regex__": "vendor", "flags": "i" } }
        ] } } });
        match manual_chunks(Some(&flagged), Path::new("/app")) {
            Some(rolldown_common::CodeSplittingMode::Advanced(m)) => {
                let groups = m.groups.expect("groups");
                let rolldown_common::MatchGroupTest::Regex(re) =
                    groups[0].test.as_ref().expect("a test")
                else {
                    panic!("a regex test");
                };
                assert!(re.matches("node_modules/VENDOR/x.js"));
            }
            other => panic!("expected groups, got {}", other.is_some()),
        }
        let external = ro_external(Some(&serde_json::json!({
            "external": [{ "__oj_regex__": "^@scope/", "flags": "i" }]
        })));
        let rolldown_utils::pattern_filter::StringOrRegex::Regex(re) = &external[0] else {
            panic!("a regex external");
        };
        assert!(re.matches("@SCOPE/pkg") && !re.matches("x/@scope/pkg"));
        let ignore = ro_sourcemap_options(Some(&serde_json::json!({
            "output": { "sourcemapIgnoreList": { "__oj_regex__": "vendor", "flags": "i" } }
        })));
        let Some(rolldown_common::SourceMapIgnoreList::StringOrRegex(
            rolldown_utils::pattern_filter::StringOrRegex::Regex(re),
        )) = ignore.ignore_list
        else {
            panic!("a regex ignore list");
        };
        assert!(re.matches("VENDOR/a.js"));
        assert_eq!(
            group_of(serde_json::json!({ "output": { "advancedChunks": groups } })),
            ["vendor-react"]
        );
        // `codeSplitting: false` is the single-chunk switch, not a groups object.
        assert!(manual_chunks(
            Some(&serde_json::json!({ "output": { "codeSplitting": false } })),
            Path::new("/app")
        )
        .is_none());
    }

    #[test]
    fn entry_scripts_get_crossorigin_once() {
        let html = r#"<script type="module" src="/assets/main-1.js"></script><script src="/other.js"></script><script type="module" crossorigin src="/assets/main-1.js"></script>"#;
        let out = add_script_crossorigin(html, "/assets/main-1.js");
        assert_eq!(
            out,
            r#"<script type="module" src="/assets/main-1.js" crossorigin></script><script src="/other.js"></script><script type="module" crossorigin src="/assets/main-1.js"></script>"#
        );
        // Untouched when no tag has that src.
        assert_eq!(add_script_crossorigin(html, "/nope.js"), html);
    }

    #[test]
    fn reporter_gzip_and_chunk_warning_follow_vite() {
        let out = scratch("reporter");
        let big = "x".repeat(20_000);
        fs::write(out.join("a.js"), &big).unwrap();
        assert!(
            gzip_size(big.as_bytes()) < 200,
            "gzip of a repetitive file is small"
        );
        assert_eq!(
            gzip_size(b""),
            20,
            "an empty gzip stream is the 20-byte header"
        );
        // rolldown's vite reporter: assets, then sheets, then chunks, each
        // ascending by size; `dist/` before the name padded to the longest
        // plus two; sizes in kB with two decimals, right-aligned; gzip for a
        // chunk, a sheet or a compressible asset (not a png); the map column
        // from the chunk's `.map` file, which has no row of its own.
        fs::write(out.join("b.js"), "x".repeat(30)).unwrap();
        fs::write(out.join("s.css"), "x".repeat(1_234)).unwrap();
        fs::write(out.join("i.html"), "x".repeat(400)).unwrap();
        fs::write(out.join("p.png"), "x".repeat(5_000)).unwrap();
        let mut emitted = vec![
            ("a.js".to_string(), 20_000),
            ("b.js".to_string(), 30),
            ("a.js.map".to_string(), 1_500),
            ("s.css".to_string(), 1_234),
            ("i.html".to_string(), 400),
            ("p.png".to_string(), 5_000),
        ];
        let report = BuildReport {
            root: out.parent().unwrap(),
            out_dir: &out,
            report_gzip: true,
            modules: 3,
            chunk_limit: Some(10),
            started: Instant::now(),
        };
        let text = format_build_report(&report, &mut emitted);
        let gz = |bytes: &[u8]| display_size(gzip_size(bytes));
        let a_gz = gz(&fs::read(out.join("a.js")).unwrap());
        let d = out.file_name().unwrap().to_string_lossy().into_owned();
        let expected = format!(
            "{d}/i.html   0.40 kB │ gzip: {:>w$}\n\
             {d}/p.png    5.00 kB\n\
             {d}/s.css    1.23 kB │ gzip: {:>w$}\n\
             {d}/b.js     0.03 kB │ gzip: {:>w$}\n\
             {d}/a.js    20.00 kB │ gzip: {:>w$} │ map: 1.50 kB\n",
            gz(&fs::read(out.join("i.html")).unwrap()),
            gz(&fs::read(out.join("s.css")).unwrap()),
            gz(&fs::read(out.join("b.js")).unwrap()),
            a_gz,
            w = a_gz.len(),
        );
        assert_eq!(text, expected);
        assert_eq!(display_size(0), "0.00 kB");
        assert_eq!(display_size(1_234_560), "1,234.56 kB");
        assert_eq!(display_size(999), "0.99 kB");
        assert_eq!(display_time(std::time::Duration::from_millis(58)), "58ms");
        assert_eq!(
            display_time(std::time::Duration::from_millis(1_234)),
            "1.23s"
        );
        let w = chunk_size_warning(500);
        assert!(w.contains("larger than 500 kB after minification"));
        assert!(w.contains(
            "- Use build.rolldownOptions.output.codeSplitting to improve chunking: https://rolldown.rs/reference/OutputOptions.codeSplitting"
        ));
        assert!(w.contains("build.chunkSizeWarningLimit"));
        // rolldown's threshold: `len.div_ceil(1000) > limit`.
        assert!(20_000usize.div_ceil(1000) > 10 && !(10_000usize.div_ceil(1000) > 10));
    }

    #[test]
    fn minify_false_still_eliminates_dead_code() {
        assert!(matches!(
            rolldown_minify(true),
            RawMinifyOptions::Bool(true)
        ));
        assert!(matches!(
            rolldown_minify(false),
            RawMinifyOptions::DeadCodeEliminationOnly
        ));
        assert_eq!(
            import_meta_hot_define(),
            ("import.meta.hot".to_string(), "undefined".to_string())
        );
    }

    #[test]
    fn non_entry_omits_isentry_and_empty_fields() {
        let m = build_manifest(
            &[ManifestEntry {
                key: "_chunk-1.js".into(),
                name: "chunk".into(),
                file: "assets/chunk-1.js".into(),
                src: None,
                is_entry: false,
                is_dynamic_entry: false,
                imports: vec![],
                dynamic_imports: vec![],
                css: vec![],
                assets: vec![],
            }],
            &[],
        );
        let row = m["_chunk-1.js"].as_object().unwrap();
        assert!(!row.contains_key("assets"));
        assert!(!row.contains_key("isEntry"));
        assert!(!row.contains_key("isDynamicEntry"));
        assert!(!row.contains_key("imports"));
        assert!(!row.contains_key("dynamicImports"));
        assert!(!row.contains_key("css"));
        assert!(!row.contains_key("src"));
    }

    #[test]
    fn lib_format_mapping() {
        assert_eq!(lib_format("es"), Some(false));
        assert_eq!(lib_format("esm"), Some(false));
        assert_eq!(lib_format("cjs"), Some(false));
        assert_eq!(lib_format("umd"), Some(true));
        assert_eq!(lib_format("iife"), Some(true));
        assert_eq!(lib_format("amd"), None);
    }

    #[test]
    fn base_normalization_and_application() {
        // decodedBase: the joins take the decoded base, BASE_URL the encoded.
        assert_eq!(decoded_base("/my%20app/").unwrap(), "/my app/");
        assert_eq!(decoded_base("my%20app").unwrap(), "/my app/");
        assert_eq!(decoded_base("/a%2Fb/").unwrap(), "/a%2Fb/");
        assert_eq!(vite_base_url("/my%20app/"), "/my%20app/");
        assert!(decoded_base("/bad%zz/")
            .unwrap_err()
            .to_string()
            .contains("malformed"));
        assert_eq!(normalize_base("/"), "/");
        assert_eq!(normalize_base(""), "./");
        assert_eq!(normalize_base("./"), "./");
        assert_eq!(normalize_base("app"), "/app/");
        assert_eq!(normalize_base("/app"), "/app/");
        assert_eq!(normalize_base("/app/"), "/app/");
        assert_eq!(with_base("assets/x-h.js", "/"), "/assets/x-h.js");
        assert_eq!(with_base("assets/x-h.js", "/app/"), "/app/assets/x-h.js");
        assert_eq!(with_base("assets/x-h.js", "./"), "./assets/x-h.js");
    }

    #[test]
    fn relative_base_is_computed_per_page_stylesheet_and_chunk() {
        assert_eq!(page_base("/app/", "nested/index.html"), "/app/");
        assert_eq!(page_base("./", "index.html"), "./");
        assert_eq!(page_base("./", "nested/index.html"), "../");
        assert_eq!(page_base("./", "a/b/index.html"), "../../");
        assert_eq!(css_asset_url("assets/img-h.png", "./", None), "./img-h.png");
        assert_eq!(
            css_asset_url("assets/img-h.png", "/app/", None),
            "/app/assets/img-h.png"
        );
        assert_eq!(
            css_asset_url(
                "static/img-h.png",
                "./",
                Some("static/[name]-[hash][extname]")
            ),
            "./img-h.png"
        );
        assert_eq!(
            css_asset_url("assets/img-h.png", "./", Some("css/[name][extname]")),
            "../assets/img-h.png"
        );
        assert_eq!(
            relative_chunk_path("assets/main-h.js", "assets/lazy-h.js"),
            "./lazy-h.js"
        );
        assert_eq!(
            relative_chunk_path("main-h.js", "assets/lazy-h.js"),
            "./assets/lazy-h.js"
        );
        assert_eq!(
            relative_chunk_path("assets/a/main-h.js", "assets/lazy-h.js"),
            "../lazy-h.js"
        );
    }

    #[test]
    fn module_script_srcs_only_module_type_absolute() {
        let html = r#"<script type="module" src="/src/main.tsx"></script>
                      <script src="/legacy.js"></script>
                      <script type="module" src="https://cdn/x.js"></script>"#;
        let srcs = module_script_srcs(html);
        assert_eq!(srcs, vec!["/src/main.tsx"]);
    }

    #[test]
    fn module_script_srcs_accepts_relative_entries() {
        let html = r#"<script type="module" src="src/index.tsx"></script>"#;
        assert_eq!(module_script_srcs(html), vec!["src/index.tsx"]);
        let html2 = r#"<script type="module" src="./app/main.ts"></script>"#;
        assert_eq!(module_script_srcs(html2), vec!["./app/main.ts"]);
    }

    #[test]
    fn is_server_module_path_matches_server_suffixes() {
        for yes in [
            "api.server.ts",
            "a/b/auth.server.tsx",
            "x.server.js",
            "y.server.jsx",
        ] {
            assert!(
                is_server_module_path(yes),
                "{yes} should be a server module"
            );
        }
        for no in [
            "api.ts",
            "server.ts",
            "api.server.css",
            "a.serverx.ts",
            "note.server.md",
        ] {
            assert!(
                !is_server_module_path(no),
                "{no} should not be a server module"
            );
        }
    }

    #[test]
    fn server_fn_prod_stub_emits_an_rpc_per_export() {
        let out = server_fn_prod_stub(&["getUser".into(), "default".into()], "/api.server.ts");
        assert!(
            out.contains("const __ojCall ="),
            "the fetch helper is inlined: {out}"
        );
        assert!(
            out.contains(
                r#"export const getUser = (...a) => __ojCall("/api.server.ts", "getUser", a);"#
            ),
            "named export stub: {out}"
        );
        assert!(
            out.contains(r#"export default (...a) => __ojCall("/api.server.ts", "default", a);"#),
            "default export stub: {out}"
        );
        let empty = server_fn_prod_stub(&[], "/x.server.ts");
        assert!(empty.contains("__ojCall"));
        assert!(
            !empty.contains("export "),
            "no exports means no stubs: {empty}"
        );
    }

    /// Whatever an inlined asset's bytes are, the module oj emits for it has to
    /// parse. The url is derived from a file oj did not write.
    fn parses(code: &str) -> bool {
        oj_compiler::compile(
            std::path::Path::new("/verify.mjs"),
            code,
            &oj_compiler::CompileOptions::prod(),
        )
        .is_ok()
    }

    #[test]
    fn an_inlined_svg_with_crlf_endings_emits_parseable_javascript() {
        // git hands a Windows checkout CRLF, and a raw carriage return cannot
        // appear in a JavaScript string literal.
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\">\r\n  <rect/>\r\n</svg>\r\n";
        let url = svg_data_url(svg);
        assert!(!url.contains('\r'), "carriage return survived: {url}");
        assert!(!url.contains('\n'), "line feed survived: {url}");
        assert!(url.starts_with("data:image/svg+xml,"), "{url}");
        assert!(url.contains("%3crect/%3e"), "content lost: {url}");
        assert!(parses(&export_default_url(&url)), "{url}");
    }

    #[test]
    fn vite_ignore_leaves_the_rest_of_the_tag_as_written() {
        assert_eq!(
            strip_script_vite_ignore(
                "<script src=\"x.js\" vite-ignore></script>\n<script type=\"module\" vite-ignore></script><script vite-ignore=\"\" src=a></script>"
            ),
            "<script src=\"x.js\" ></script>\n<script type=\"module\" ></script><script  src=a></script>"
        );
        assert_eq!(
            rewrite_html_asset_attrs(
                "<link rel=\"stylesheet\" href=\"/x.css\" vite-ignore />",
                |_, _, _, _, _| None
            ),
            "<link rel=\"stylesheet\" href=\"/x.css\"  />"
        );
    }

    #[test]
    fn an_import_map_moves_before_the_first_module_script() {
        let page = "<head>\n  <link rel=\"modulepreload\" href=\"a\">\n  <script type=\"module\" src=\"m.js\"></script>\n  <script type=\"importmap\">\n    { \"imports\": {} }\n  </script>\n</head>";
        assert_eq!(
            move_import_map(page),
            "<head>\n  <script type=\"importmap\">\n    { \"imports\": {} }\n  </script>\n  <link rel=\"modulepreload\" href=\"a\">\n  <script type=\"module\" src=\"m.js\"></script>\n\n</head>"
        );
        // Already first: moved all the same (Vite's hook cuts and reinserts
        // it, the linebreak it left behind standing); no module script: untouched.
        let first = "<script type=importmap>{}</script>\n<script type=module></script>";
        assert_eq!(
            move_import_map(first),
            "\n<script type=importmap>{}</script>\n<script type=module></script>"
        );
        let alone = "<p></p><script type=\"importmap\">{}</script>";
        assert_eq!(move_import_map(alone), alone);
    }

    #[test]
    fn classic_script_imports_are_found_outside_literals_and_members() {
        let code = "const a = 'import(\"no\")'; // import('no')\nfoo.import('no'); import( \"./a.js\" ); x = import('b.js')";
        let found: Vec<String> = classic_script_imports(code)
            .into_iter()
            .map(|(_, _, u)| u)
            .collect();
        assert_eq!(found, ["./a.js", "b.js"]);
        assert_eq!(
            rewrite_classic_script_imports(
                "<script>import('./a.js')</script><script type=\"module\">import('./a.js')</script>",
                |url| Some(format!("/base/{}", url.trim_start_matches("./")))
            ),
            "<script>import('/base/a.js')</script><script type=\"module\">import('./a.js')</script>"
        );
    }

    #[test]
    fn uris_decode_like_javascript() {
        assert_eq!(decode_uri("sp%20ace.png").as_deref(), Some("sp ace.png"));
        // A reserved character's escape stays encoded, a bad escape fails.
        assert_eq!(decode_uri("a%2Fb%3Fc").as_deref(), Some("a%2Fb%3Fc"));
        assert_eq!(decode_uri("100%.png"), None);
        assert_eq!(decode_uri("%E2%9C%93").as_deref(), Some("\u{2713}"));
        assert_eq!(decode_uri("%E2%9C").as_deref(), None);
    }

    #[test]
    fn asset_import_queries_split_like_vite() {
        assert_eq!(strip_no_inline_query("?no-inline"), "");
        assert_eq!(strip_no_inline_query("?no-inline&x=1"), "?x=1");
        assert_eq!(strip_no_inline_query("?x=1&no-inline"), "?x=1");
        assert_eq!(strip_no_inline_query("?no-inlined"), "?no-inlined");
        assert_eq!(asset_import_postfix("url&x=1"), "?x=1");
        assert_eq!(asset_import_postfix("no-inline&foo=bar"), "?foo=bar");
        assert_eq!(asset_import_postfix("url"), "");
        assert!(asset_query_only("v=1") && asset_query_only("url&x=1"));
        assert!(
            !asset_query_only("raw") && !asset_query_only("worker&x=1") && !asset_query_only("")
        );
    }

    #[test]
    fn svg_data_urls_encode_everything_that_would_break_the_url_or_the_literal() {
        let cases = [
            ("<svg/>", "%3csvg/%3e"),
            ("<svg a=\"b\"/>", "%3csvg%20a='b'/%3e"),
            ("<svg>100%</svg>", "%3csvg%3e100%25%3c/svg%3e"),
            ("<svg fill=\"#fff\"/>", "%3csvg%20fill='%23fff'/%3e"),
            // A backslash stands, as in Vite (the module literal escapes it).
            ("<svg>a\\b</svg>", "%3csvg%3ea\\b%3c/svg%3e"),
            // Vite: whitespace between tags is dropped, other runs become one %20.
            (
                "  <svg>\n  <rect   x=\"1\"/>\n</svg>  ",
                "%3csvg%3e%3crect%20x='1'/%3e%3c/svg%3e",
            ),
        ];
        for (svg, expected_tail) in cases {
            let url = svg_data_url(svg);
            assert_eq!(url, format!("data:image/svg+xml,{expected_tail}"));
            assert!(parses(&export_default_url(&url)), "{url}");
        }
        // Line and paragraph separators are string-literal terminators too.
        for terminator in ["\u{2028}", "\u{2029}", "\r", "\n", "\r\n"] {
            let url = svg_data_url(&format!("<svg>{terminator}</svg>"));
            assert_eq!(url, "data:image/svg+xml,%3csvg%3e%3c/svg%3e");
            assert!(parses(&export_default_url(&url)));
        }
        // Text, foreignObject and nested quotes cannot be rewritten safely: base64 (Vite).
        for svg in [
            "<svg><text>hi</text></svg>",
            "<svg><foreignObject/></svg>",
            "<svg title=\"it's\"/>",
            "<svg title='say \"hi\"'/>",
            // Vite's nestedQuotesRE reads across an unbalanced pair too:
            // `"c'd"` here, though the quotes pair up as `"b"` and `"e"`.
            "<svg a=\"b\"c'd\"e\"/>",
        ] {
            let url = svg_data_url(svg);
            assert!(
                url.starts_with("data:image/svg+xml;base64,"),
                "{svg} -> {url}"
            );
            assert_eq!(
                url,
                format!("data:image/svg+xml;base64,{}", b64(svg.as_bytes()))
            );
        }
        assert!(
            svg_data_url("<svg a=\"b\" c='d'/>").starts_with("data:image/svg+xml,"),
            "separate quote styles are fine"
        );
        // A backslash stands as Vite leaves it (a CSS `url()` takes the
        // same bytes, so the sheet hashes as Vite's).
        assert_eq!(
            svg_data_url("<svg>a\\b</svg>"),
            "data:image/svg+xml,%3csvg%3ea\\b%3c/svg%3e"
        );
    }

    #[test]
    fn a_default_export_of_a_url_is_always_a_valid_module() {
        for url in [
            "data:image/png;base64,AAAA",
            "/assets/a-0123.png",
            "",
            "a\"b",
            "a\\b",
            "a\nb",
            "a\rb",
            "a\u{2028}b",
            "a\0b",
            "café/🚀.png",
        ] {
            let module = export_default_url(url);
            assert!(parses(&module), "{url:?} -> {module}");
        }
    }

    #[test]
    fn a_css_modules_url_import_is_vites_error() {
        assert!(is_css_module_path("/app/src/a.module.css"));
        assert!(is_css_module_path("/app/src/a.module.scss"));
        assert!(!is_css_module_path("/app/src/module.css"));
        assert!(!is_css_module_path("/app/src/a.module.txt"));
    }

    /// Vite's workerImportMetaUrl plugin on a worker's options: static ones
    /// pass, `/* @vite-ignore */` passes, a value Vite cannot evaluate is
    /// its error unless the `type` is still readable.
    #[test]
    fn worker_options_must_be_static() {
        let check = |code: &str| {
            let clean = oj_compiler::meta_glob::strip_literals(code);
            let url_end = code.find("import.meta.url)").unwrap() + "import.meta.url)".len();
            check_worker_options(code, &clean, url_end).map_err(|e| e.to_string())
        };
        assert_eq!(
            check("new Worker(new URL('./w.js', import.meta.url))"),
            Ok(())
        );
        assert_eq!(
            check("new Worker(new URL('./w.js', import.meta.url), { type: 'module' })"),
            Ok(())
        );
        assert_eq!(
            check("new Worker(new URL('./w.js', import.meta.url), { type: 'module', name: 'x' },)"),
            Ok(())
        );
        assert_eq!(
            check("new Worker(new URL('./w.js', import.meta.url), /* @vite-ignore */ opts)"),
            Ok(())
        );
        assert_eq!(
            check("new Worker(new URL('./w.js', import.meta.url), { name })"),
            Ok(()),
            "a non-static value without a type still reads as classic"
        );
        assert_eq!(
            check("new Worker(new URL('./w.js', import.meta.url), { ...rest, type: 'module' })"),
            Ok(())
        );
        let err = check("new Worker(new URL('./w.js', import.meta.url), opts)").unwrap_err();
        assert_eq!(
            err,
            "Vite is unable to parse the worker options as the value is not static. To ignore this error, please use /* @vite-ignore */ in the worker options."
        );
        let err =
            check("new Worker(new URL('./w.js', import.meta.url), { type: 'module', ...rest })")
                .unwrap_err();
        assert!(
            err.starts_with("Expected object spread to be used before"),
            "{err}"
        );
        let err =
            check("new Worker(new URL('./w.js', import.meta.url), { type: t, name })").unwrap_err();
        assert_eq!(
            err,
            "Expected worker options type property to be a literal value."
        );
    }

    #[test]
    fn worker_iife_resolves_relative_urls_from_self_location() {
        assert_eq!(
            relative_url_mechanism(OutputFormat::Iife, true, "big-HASH.png"),
            "new URL('big-HASH.png', self.location.href).href"
        );
        assert!(relative_url_mechanism(OutputFormat::Iife, false, "x.png").contains("document"));
        assert_eq!(
            relative_url_mechanism(OutputFormat::Esm, true, "x.png"),
            "new URL('x.png', import.meta.url).href"
        );
    }

    /// Vite's renderAssetUrlInJS writes a runtime URL between the literal's
    /// quotes as `"+<runtime>+"`, a plain one as the quoted text minus the
    /// quotes.
    #[test]
    fn a_built_url_splices_into_its_string_literal() {
        assert_eq!(
            BuiltUrl::Runtime("new URL('a.css', import.meta.url).href".into()).in_string(),
            "\"+new URL('a.css', import.meta.url).href+\""
        );
        assert_eq!(
            BuiltUrl::Text("/assets/a\"b.css".into()).in_string(),
            "/assets/a\\\"b.css"
        );
        let marker = file_url_placeholder("abc", "?v=1");
        assert_eq!(marker, format!("{FILE_URL_MARK}616263__3f763d31__"));
        assert_eq!(from_hex("3f763d31").as_deref(), Some("?v=1"));
        assert_eq!(from_hex("").as_deref(), Some(""));
    }

    /// Vite's shouldInline order: the id's query first, then a library
    /// (always) and an entry (never), then the file kind, then the limit.
    #[test]
    fn should_inline_in_vites_order() {
        let rule = |no_inline, inline, lib, is_entry, limit| InlineRule {
            no_inline,
            inline,
            lib,
            is_entry,
            limit,
        };
        let small = b"x".as_slice();
        let lfs = b"version https://git-lfs.github.com/spec/v1".as_slice();
        assert!(
            rule(false, false, false, false, InlineLimit::Bytes(4096)).inlines("a.png", "", small)
        );
        assert!(
            !rule(false, false, false, false, InlineLimit::Bytes(1)).inlines("a.png", "", small)
        );
        assert!(
            !rule(true, true, true, false, InlineLimit::Bytes(4096)).inlines("a.png", "", small)
        );
        assert!(rule(false, false, true, false, InlineLimit::Bytes(0)).inlines("a.html", "", lfs));
        assert!(
            !rule(false, false, false, true, InlineLimit::Bytes(4096)).inlines("a.png", "", small)
        );
        assert!(!rule(false, false, false, false, InlineLimit::Bytes(4096))
            .inlines("a.html", "", small));
        assert!(!rule(false, false, false, false, InlineLimit::Bytes(4096))
            .inlines("a.svg", "#id", small));
        assert!(
            !rule(false, false, false, false, InlineLimit::Bytes(4096)).inlines("a.png", "", lfs)
        );
        assert!(
            rule(false, false, false, false, InlineLimit::Decided(true)).inlines("a.png", "", lfs)
        );
        assert!(
            !rule(false, false, false, false, InlineLimit::Decided(false))
                .inlines("a.png", "", small)
        );
    }

    #[test]
    fn wasm_ids_past_init() {
        assert_eq!(wasm_module_kind("/a/m.wasm"), Some(WasmModuleKind::Direct));
        assert_eq!(
            wasm_module_kind("/a/m.wasm?source"),
            Some(WasmModuleKind::Source)
        );
        assert_eq!(
            wasm_module_kind("/a/m.wasm?vite-wasm-instance"),
            Some(WasmModuleKind::Instance)
        );
        assert_eq!(wasm_module_kind("/a/m.wasm?init"), None);
        assert_eq!(wasm_module_kind("/a/m.wasm?url"), None);
        assert_eq!(wasm_module_kind("/a/m.js"), None);
    }

    /// The import and export sections of a binary, as Vite reads them
    /// through `WebAssembly.Module.imports/exports`.
    #[test]
    fn wasm_imports_and_exports_are_parsed() {
        assert_eq!(parse_wasm(b"\0asm\x01\0\0\0"), Ok(WasmInfo::default()));
        assert!(parse_wasm(b"nope").unwrap_err().contains("magic"));
        // (module (import "env" "log" (func)) (import "env" "g" (global i32))
        //   (import "wasm:js-string" "concat" (func)) (func) (global i32 (i32.const 0))
        //   (export "run" (func 1)) (export "g" (global 0)) (export "a-b" (func 1)))
        let mut m: Vec<u8> = b"\0asm\x01\0\0\0".to_vec();
        let section = |id: u8, body: &[u8]| {
            let mut s = vec![id, body.len() as u8];
            s.extend_from_slice(body);
            s
        };
        // type section: one func type () -> ()
        m.extend(section(1, &[1, 0x60, 0, 0]));
        let mut imports = vec![3u8];
        imports.extend([3, b'e', b'n', b'v', 3, b'l', b'o', b'g', 0, 0]);
        imports.extend([3, b'e', b'n', b'v', 1, b'g', 3, 0x7f, 0]);
        imports.extend([14]);
        imports.extend_from_slice(b"wasm:js-string");
        imports.extend([6]);
        imports.extend_from_slice(b"concat");
        imports.extend([0, 0]);
        m.extend(section(2, &imports));
        m.extend(section(3, &[1, 0]));
        m.extend(section(6, &[1, 0x7f, 0, 0x41, 0, 0x0b]));
        let mut exports = vec![3u8];
        exports.extend([3, b'r', b'u', b'n', 0, 2]);
        exports.extend([1, b'g', 3, 0]);
        exports.extend([3, b'a', b'-', b'b', 0, 2]);
        m.extend(section(7, &exports));
        let info = parse_wasm(&m).unwrap();
        assert_eq!(
            info,
            WasmInfo {
                imports: vec![(
                    "env".into(),
                    vec![
                        WasmName {
                            name: "log".into(),
                            is_global: false
                        },
                        WasmName {
                            name: "g".into(),
                            is_global: true
                        },
                    ]
                )],
                exports: vec![
                    WasmName {
                        name: "run".into(),
                        is_global: false
                    },
                    WasmName {
                        name: "g".into(),
                        is_global: true
                    },
                    WasmName {
                        name: "a-b".into(),
                        is_global: false
                    },
                ],
                has_global_export: true,
            }
        );
        // Vite's glue for it, text for text.
        assert_eq!(
            wasm_instance_glue(&info, "__vite__initWasm", "__vite__wasmUrl"),
            "import * as __vite__wasmImport_0 from \"env\";\n\
             import * as __vite__wasmImportInstance_0 from \"env?vite-wasm-instance\";\n\
             const __vite__wasmModule = (await __vite__initWasm(__vite__wasmUrl, { \"env\": { \"log\": __vite__wasmImport_0[\"log\"], \"g\": __vite__wasmImportInstance_0[\"g\"] } })).exports;\n\
             const {\n  run,\n  g,\n  \"a-b\": __vite__wasmExport_2,\n} = __vite__wasmModule;\n\
             export {\n  run,\n  g,\n  __vite__wasmExport_2 as \"a-b\",\n};"
        );
        assert_eq!(
            wasm_wrapper_glue(&info, "/m.wasm?vite-wasm-instance"),
            "export * from \"/m.wasm?vite-wasm-instance\";\n\
             import { g as __vite__wasmGlobal_1 } from \"/m.wasm?vite-wasm-instance\";\n\
             let g;\n\
             try { g = __vite__wasmGlobal_1.value; } catch {}\n\
             export { g };"
        );
        assert_eq!(
            wasm_instance_glue(&WasmInfo::default(), "__vite__initWasm", "__vite__wasmUrl"),
            "const __vite__wasmModule = (await __vite__initWasm(__vite__wasmUrl, {})).exports;"
        );
    }

    #[test]
    fn source_phase_imports_of_wasm_become_source_modules() {
        assert_eq!(rewrite_wasm_source_phase("import x from './a.wasm'"), None);
        assert_eq!(
            rewrite_wasm_source_phase(
                "import source m from './m.wasm';\nimport source j from './j.js';"
            )
            .as_deref(),
            Some("import m from \"./m.wasm?source\";\nimport source j from './j.js';")
        );
        assert_eq!(
            rewrite_wasm_source_phase("const m = await import.source('./m.wasm?x=1#h')").as_deref(),
            Some("const m = await import(\"./m.wasm?source&x=1#h\").then((m) => m.default)")
        );
    }

    #[test]
    fn every_asset_extension_has_a_real_mime_type() {
        // `is_build_asset` decides what gets inlined; `asset_mime` decides what
        // the browser is told it is. A gap between them inlines a file the page
        // then refuses to render.
        for ext in [
            "png", "jpg", "jpeg", "gif", "webp", "avif", "ico", "bmp", "svg", "woff", "woff2",
            "ttf", "otf", "eot", "mp4", "webm", "mov", "mp3", "wav", "ogg",
        ] {
            assert!(
                is_build_asset(Path::new("/"), &format!("/src/a.{ext}")),
                "{ext} not an asset"
            );
            assert_ne!(
                asset_mime(ext),
                "application/octet-stream",
                "{ext} has no mime type"
            );
        }
        // A query does not change the classification.
        assert!(is_build_asset(Path::new("/"), "/src/a.png?url"));
        // Same list as the dev server, case-insensitive like Vite.
        assert!(is_build_asset(Path::new("/"), "/src/photo.JPG"));
        assert!(is_build_asset(Path::new("/"), "/src/doc.pdf"));
        assert!(is_build_asset(Path::new("/"), "/src/site.webmanifest"));
        assert_eq!(asset_mime("PNG"), "image/png");
        assert!(!is_build_asset(Path::new("/"), "/src/a.tsx"));
        assert!(!is_build_asset(Path::new("/"), "/src/a.png.tsx"));
        assert!(!is_build_asset(Path::new("/"), ""));
        // An unknown extension falls back rather than guessing.
        assert_eq!(asset_mime("xyz"), "application/octet-stream");
    }

    #[test]
    fn base64_matches_the_reference_vectors() {
        // RFC 4648 section 10, plus the padding boundaries.
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b"foob"), "Zm9vYg==");
        assert_eq!(b64(b"fooba"), "Zm9vYmE=");
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
        // High bytes must not sign-extend.
        assert_eq!(b64(&[0xff, 0xff, 0xff]), "////");
        assert_eq!(b64(&[0x00, 0x00, 0x00]), "AAAA");
        assert_eq!(b64(&[0xfb, 0xff, 0xbf]), "+/+/");
        // Length is always a multiple of four.
        for len in 0..64 {
            let bytes: Vec<u8> = (0..len).map(|i| i as u8).collect();
            assert_eq!(b64(&bytes).len() % 4, 0, "len {len}");
        }
    }

    #[test]
    fn asset_query_slices_the_specifier() {
        assert_eq!(
            asset_query("./w.ts?inline&worker"),
            Some(("./w.ts", "worker&inline"))
        );
        assert_eq!(
            asset_query("/abs/a.png?url&no-inline"),
            Some(("/abs/a.png", "no-inline"))
        );
        assert_eq!(asset_query("./a.png?v=1"), None);
        assert_eq!(asset_query("./a.png"), None);
        // The query alone, as the loaders hold it.
        assert_eq!(asset_query_kind("url&inline"), Some("inline"));
        assert_eq!(
            asset_query_kind("sharedworker&url"),
            Some("sharedworker&url")
        );
        assert_eq!(asset_query_kind(""), None);
        assert_eq!(asset_query_kind("tsr-split=component"), None);
        // Vite's word boundary on a `?`-less query.
        assert!(query_has_word("inline", "inline"));
        assert!(query_has_word("inline=1", "inline"));
        assert!(query_has_word("v=1&no-inline-x", "no-inline"));
        assert!(!query_has_word("inlinex", "inline"));
        assert!(!query_has_word("inline_", "inline"));
        assert!(!query_has_word("", "inline"));
    }

    #[test]
    fn json_str_quotes_as_a_json_value_does() {
        for text in [
            "plain",
            "a\"b\\c",
            "tab\there\nnext",
            "\u{2028}\u{2029}",
            "\u{0}\u{1f}\u{7f}",
            "\u{e9}moji \u{1f389}",
            "</script>",
            "",
        ] {
            assert_eq!(
                json_str(text),
                serde_json::Value::String(text.to_string()).to_string()
            );
        }
        // Inside a literal: the quoted text minus its quotes.
        assert_eq!(
            BuiltUrl::Text("a\"b\\".to_string()).in_string(),
            "a\\\"b\\\\"
        );
        assert_eq!(BuiltUrl::Text(String::new()).in_string(), "");
    }

    #[test]
    fn rebase_css_urls_borrows_a_sheet_without_urls() {
        let resolve = oj_css::CssResolveConfig::default();
        let opts = CssAssetOpts {
            inline_limit: 4096,
            asset_names: None,
            resolve: resolve.as_ref(),
            known_assets: None,
            url_base: None,
            urls: None,
            host: None,
            emitter: None,
        };
        let mut emitted = Vec::new();
        let mut seen = std::collections::HashMap::new();
        let css = ".a{color:red}@import \"x.css\";";
        let out = rebase_css_urls(
            css,
            Path::new("/app/src"),
            Path::new("/app/dist"),
            "/",
            opts,
            &mut emitted,
            &mut seen,
        );
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&*out, css);
        assert!(emitted.is_empty());
    }

    #[test]
    fn asset_queries_split_in_any_combination() {
        assert_eq!(
            split_asset_query("./w.ts?worker"),
            Some(("./w.ts".into(), "worker".into()))
        );
        assert_eq!(
            split_asset_query("./w.ts?worker&inline"),
            Some(("./w.ts".into(), "worker&inline".into()))
        );
        assert_eq!(
            split_asset_query("./w.ts?inline&worker"),
            Some(("./w.ts".into(), "worker&inline".into()))
        );
        assert_eq!(
            split_asset_query("./w.ts?url&sharedworker"),
            Some(("./w.ts".into(), "sharedworker&url".into()))
        );
        assert_eq!(
            split_asset_query("./a.png?url"),
            Some(("./a.png".into(), "url".into()))
        );
        assert_eq!(
            split_asset_query("./a.png?url&v=1"),
            None,
            "foreign params are not oj queries"
        );
        assert_eq!(split_asset_query("./a.png?v=1"), None);
        // Vite's inlineRE / noInlineRE are word-bounded: `inline=1` and
        // `no-inline-x` count, `inlinex` does not; `url` matches whole.
        for (spec, want) in [
            ("./a.png?no-inline=1", "no-inline"),
            ("./a.png?url&no-inline-x", "no-inline"),
            ("./a.png?inline=1", "inline"),
            ("./a.png?url&inline-x", "inline"),
            ("./a.png?inline&no-inline=1", "no-inline"),
            ("./w.ts?worker&inline=1", "worker&inline"),
        ] {
            assert_eq!(
                split_asset_query(spec),
                Some((spec.split('?').next().unwrap().into(), want.into())),
                "{spec}"
            );
        }
        assert_eq!(split_asset_query("./a.png?inlinex"), None);
        assert_eq!(
            split_asset_query("./a.png?url=1"),
            None,
            "urlRE matches whole"
        );
        // Vite's rawRE: `raw` anywhere, ahead of `url`/`inline`, after workers.
        for spec in [
            "./a.css?v=1&raw",
            "./a.css?raw&v=1",
            "./a.png?raw&url",
            "./a.css?inline&raw",
        ] {
            let file = spec.split('?').next().unwrap().to_string();
            assert_eq!(
                split_asset_query(spec),
                Some((file, "raw".into())),
                "{spec}"
            );
        }
        assert_eq!(split_asset_query("./a.css?v=1&raw=1"), None);
        assert_eq!(
            split_asset_query("./w.ts?worker&raw"),
            Some(("./w.ts".into(), "worker".into()))
        );
        assert_eq!(split_asset_query("./a.png"), None);
        assert_eq!(
            worker_id_parts("/x/w.ts?worker&inline"),
            Some(("/x/w.ts", "Worker", true, false))
        );
        assert_eq!(
            worker_id_parts("/x/w.ts?sharedworker&url"),
            Some(("/x/w.ts", "SharedWorker", false, true))
        );
        assert_eq!(worker_id_parts("/x/w.ts?url"), None);
    }

    // Vite's vite:css and vite:css-post transform filter: include
    // /\.(css|less|sass|scss|styl|stylus|pcss|postcss|sss)(?:$|\?)/, exclude
    // /[?&](?:worker|sharedworker|raw|url)\b/. The ids it takes are the ones
    // whose "post" transforms alone run on the module in the sheet's place.
    #[test]
    fn compiled_stylesheets_are_the_ids_vites_css_plugins_take() {
        for id in [
            "/x/a.css",
            "/x/a.scss",
            "/x/a.sass",
            "/x/a.less",
            "/x/a.styl",
            "/x/a.stylus",
            "/x/a.pcss",
            "/x/a.postcss",
            "/x/a.sss",
            "/x/a.module.css",
            "/x/a.css?inline",
            "/x/a.scss?inline",
            "/x/a.css?transform-only",
            "/x/a.css?v=1",
            "/x/a.css?direct",
        ] {
            assert!(is_compiled_stylesheet(id), "{id}");
        }
        for id in [
            "/x/a.css?raw",
            "/x/a.css?url",
            "/x/a.scss?url",
            "/x/a.css?worker",
            "/x/a.css?sharedworker",
            "/x/a.css?worker&url",
            "/x/a.js",
            "/x/a.css.js",
            "/x/a.ts?inline",
        ] {
            assert!(!is_compiled_stylesheet(id), "{id}");
        }
        // oj loads these as plain assets, uncompiled, where Vite has no
        // counterpart (`?no-inline`) or serves the file as is (public).
        assert!(!is_compiled_stylesheet("/x/a.css?no-inline"));
        assert!(!is_compiled_stylesheet(&format!(
            "{PUBLIC_FILE_ID}a.css?url"
        )));
        // `raw` anywhere in the query is raw text, as Vite's rawRE reads it.
        assert!(!is_compiled_stylesheet("/x/a.css?v=1&raw"));
        assert!(!is_compiled_stylesheet("/x/a.css?raw&v=1"));
        assert!(is_compiled_stylesheet("/x/a.css?v=1&rawx"));
    }

    #[test]
    fn asset_file_names_render_vite_placeholders() {
        assert_eq!(
            render_asset_name(None, "bg", "0123456789abcdef", "png"),
            "assets/bg-01234567.png"
        );
        assert_eq!(
            render_asset_name(
                Some("static/[name].[hash][extname]"),
                "bg",
                "0123456789abcdef",
                "png"
            ),
            "static/bg.01234567.png"
        );
        assert_eq!(
            render_asset_name(
                Some("[ext]/[name]-[hash].[ext]"),
                "app",
                "abcdef0123456789",
                "css"
            ),
            "css/app-abcdef01.css"
        );
        assert_eq!(render_asset_name(None, "x", "abcd", ""), "assets/x-abcd");
    }

    #[test]
    fn content_hashes_are_rolldowns_and_name_files_as_vite_does() {
        // Pinned: rolldown's own vector for its asset hash (xxh3-128, url-safe
        // base64), so oj's names cannot drift from Vite's.
        assert_eq!(content_hash(b"hello"), "YOFJeqs95x38-Gwetwem1");
        assert_ne!(content_hash(&[0x00]), content_hash(&[0x01]));
        // The stylesheet Vite 8 wrote as `index-Dd1cQZtR.css`: its name hashes
        // the sheet with Vite's `/*$vite$:1*/` marker the file does not keep.
        let sheet =
            "body{margin:0}.b{color:#00f;background:url(/assets/bg-ImMoGWfP.png)}.a{color:red}\n";
        assert_eq!(&css_asset_hash(sheet)[..8], "Dd1cQZtR");
        assert_eq!(
            render_asset_name(None, "index", &css_asset_hash(sheet), "css"),
            "assets/index-Dd1cQZtR.css"
        );
        // `[hash:N]` takes N characters (1 to 21), `[hash]` 8.
        let hash = content_hash(b"hello");
        assert_eq!(
            render_asset_name(Some("x/[name].[hash:4]-[hash][extname]"), "a", &hash, "png"),
            "x/a.YOFJ-YOFJeqs9.png"
        );
        assert_eq!(
            render_asset_name(Some("[hash:99][ext]"), "a", &hash, "png"),
            "YOFJeqs95x38-Gwetwem1png"
        );
    }

    #[test]
    fn transitive_imports_terminates_on_a_cycle() {
        let mut map = std::collections::HashMap::new();
        map.insert("a".to_string(), vec!["b".to_string()]);
        map.insert("b".to_string(), vec!["c".to_string(), "a".to_string()]);
        map.insert("c".to_string(), vec!["b".to_string()]);
        let reachable = transitive_imports("a", &map);
        assert_eq!(
            reachable.into_iter().collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        // An unknown entry reaches nothing.
        assert!(transitive_imports("missing", &map).is_empty());
        // A self-import terminates.
        let mut selfish = std::collections::HashMap::new();
        selfish.insert("a".to_string(), vec!["a".to_string()]);
        assert_eq!(
            transitive_imports("a", &selfish)
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["a"]
        );
    }

    #[test]
    fn ordered_sync_chunks_puts_dependencies_before_dependents() {
        let map = |pairs: &[(&str, &[&str])]| {
            pairs
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string(),
                        v.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>()
        };
        // entry -> base, and entry -> mid which -> deep.
        let imports = map(&[
            ("entry.js", &["base.js", "mid.js"]),
            ("mid.js", &["deep.js"]),
        ]);
        assert_eq!(
            sync_chunks_in_order(&["entry.js"], &imports),
            vec!["base.js", "deep.js", "mid.js", "entry.js"]
        );
        // A shared dep is visited once, and a cycle terminates.
        let shared = map(&[
            ("a.js", &["shared.js", "b.js"]),
            ("b.js", &["shared.js", "a.js"]),
        ]);
        assert_eq!(
            sync_chunks_in_order(&["a.js"], &shared),
            vec!["shared.js", "b.js", "a.js"]
        );
        // A dep shared by two entries is emitted once, under the first.
        let entries = map(&[
            ("x.js", &["shared.js"]),
            ("y.js", &["shared.js", "y-only.js"]),
        ]);
        assert_eq!(
            sync_chunks_in_order(&["x.js", "y.js"], &entries),
            vec!["shared.js", "x.js", "y-only.js", "y.js"]
        );
    }

    // A page's `<link>` order must follow the chunk graph, not Rolldown's
    // output order: Vite links an imported (shared/vendor) stylesheet before the
    // entry's own, so a module rule wins the equal-specificity tie.
    #[test]
    fn page_css_files_orders_shared_css_before_the_entry_css() {
        let chunk_css = vec![
            ("entry.js".to_string(), "entry.css".to_string()),
            ("base.js".to_string(), "base.css".to_string()),
        ];
        let mut imports_map = std::collections::HashMap::new();
        imports_map.insert("entry.js".to_string(), vec!["base.js".to_string()]);
        assert_eq!(
            page_css_files(&chunk_css, "entry.js", &imports_map),
            ["base.css", "entry.css"]
        );
        // A chunk that is not synchronously reachable keeps its CSS unlinked.
        let dyn_css = vec![
            ("entry.js".to_string(), "entry.css".to_string()),
            ("lazy.js".to_string(), "lazy.css".to_string()),
        ];
        assert_eq!(
            page_css_files(&dyn_css, "entry.js", &std::collections::HashMap::new()),
            ["entry.css"]
        );
    }

    // Vite's addDeps: a lazy chunk's own stylesheet after the CSS of the chunks
    // it imports, and nothing the importer already has.

    #[test]
    fn asset_names_are_sanitized_without_collapsing_to_nothing() {
        assert_eq!(sanitize_asset_name("logo.png"), "logo.png");
        // rolldown's sanitizeFileName: a space and a non-ASCII letter stand
        // (`assets/my logo-HASH.png`, the URL encoding the space); `?`, `#`,
        // `*`, `:` and control characters are `_`.
        assert_eq!(sanitize_asset_name("my logo.png"), "my logo.png");
        assert_eq!(sanitize_asset_name("a/b.png"), "a_b.png");
        assert_eq!(sanitize_asset_name("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(sanitize_asset_name("a\0b.png"), "a_b.png");
        assert_eq!(sanitize_asset_name("café.png"), "café.png");
        assert_eq!(sanitize_asset_name("a?b#c*d:e.png"), "a_b_c_d_e.png");
        assert!(sanitize_asset_name("").is_empty());
    }

    #[test]
    fn human_bytes_scales_by_threshold() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(512), "512B");
        assert_eq!(human_bytes(1023), "1023B");
        assert_eq!(human_bytes(1024), "1.0kB");
        assert_eq!(human_bytes(1536), "1.5kB");
        assert_eq!(human_bytes(1_048_575), "1024.0kB");
        assert_eq!(human_bytes(1_048_576), "1.0MB");
        assert_eq!(human_bytes(3_145_728), "3.0MB");
    }

    #[test]
    fn rewrite_link_hrefs_keeps_the_pages_quoting() {
        let html = "<link rel='stylesheet' href='/site.css'><link rel=stylesheet href=/site.css><link rel=\"stylesheet\" href = \"/site.css\"><link href=\"/other.css\">";
        let out = rewrite_link_hrefs(html, "/site.css", "/assets/site-abc.css");
        assert_eq!(
            out,
            "<link rel='stylesheet' href='/assets/site-abc.css'><link rel=stylesheet href=/assets/site-abc.css><link rel=\"stylesheet\" href = \"/assets/site-abc.css\"><link href=\"/other.css\">"
        );
        assert_eq!(
            rewrite_link_hrefs("<p>no links</p>", "/a", "/b"),
            "<p>no links</p>"
        );
    }

    #[test]
    fn stylesheet_hrefs_take_local_stylesheet_links_only() {
        let html = r#"<html><head>
          <link rel="stylesheet" href="/src/base.css">
          <link rel="stylesheet" href="./src/theme.scss">
          <link rel="stylesheet" href="https://cdn.test/x.css">
          <link rel="icon" href="favicon.ico">
          <link rel="modulepreload" href="/assets/chunk.js">
        </head></html>"#;
        assert_eq!(
            stylesheet_hrefs(html),
            vec!["/src/base.css".to_string(), "./src/theme.scss".to_string()]
        );
    }

    #[test]
    fn inline_module_scripts_become_html_proxy_entries() {
        let html = "<html><body>\n<script type=\"module\">import { x } from \"./src/x.js\"; x();</script>\n<script type=\"module\" src=\"/src/main.js\"></script>\n<script>var legacy = 1;</script>\n<script type=\"module\">console.log(2)</script></body></html>";
        let blocks = inline_module_scripts(html);
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].2.contains("import { x }"));
        let (out, entries) = externalize_inline_scripts(html, Path::new("/app/index.html"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "/@oj-inline/0.js");
        assert_eq!(entries[0].1, "/app/index.html?html-proxy&index=0.js");
        // html.ts counts the `src` module script between the two: Vite's
        // `inlineModuleIndex` names the second inline one `index=2`.
        assert_eq!(entries[1].1, "/app/index.html?html-proxy&index=2.js");
        assert!(
            out.contains("<script type=\"module\" src=\"/@oj-inline/0.js\"></script>"),
            "{out}"
        );
        assert!(
            out.contains("<script type=\"module\" src=\"/@oj-inline/2.js\"></script>"),
            "{out}"
        );
        assert!(
            !out.contains("console.log(2)"),
            "inline body removed: {out}"
        );
        assert!(
            out.contains("var legacy = 1;"),
            "classic scripts untouched: {out}"
        );
        assert!(
            out.contains("src=\"/src/main.js\""),
            "external module kept: {out}"
        );
        // The placeholder is picked up as a module entry src.
        assert!(module_script_srcs(&out).contains(&"/@oj-inline/0.js".to_string()));
    }

    #[test]
    fn inline_module_scripts_match_any_attribute_quoting() {
        let html = "<script type='module'>import a from './a.ts'</script>\n\
                    <script type=module>import b from './b.ts'</script>\n\
                    <script type = \"MODULE\" data-src='/x.js'>import c from './c.ts'</script>\n\
                    <script type = \"module\" data-src='/x.js'>import c from './c.ts'</script>\n\
                    <script type='module' src='/src/main.ts'></script>\n\
                    <script type='text/javascript'>var d = 1;</script>";
        let blocks = inline_module_scripts(html);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert!(blocks[0].2.contains("'./a.ts'"));
        assert!(blocks[1].2.contains("'./b.ts'"));
        assert!(blocks[2].2.contains("'./c.ts'"));
        let (out, entries) = externalize_inline_scripts(html, Path::new("/app/index.html"));
        assert_eq!(entries.len(), 3);
        assert!(!out.contains("./a.ts"), "{out}");
        // html.ts reads the exact value `module`: `type="MODULE"` is a
        // classic script, kept as written.
        assert!(
            out.contains(
                "<script type = \"MODULE\" data-src='/x.js'>import c from './c.ts'</script>"
            ),
            "{out}"
        );
        assert!(
            out.contains("src='/src/main.ts'"),
            "external module kept: {out}"
        );
        assert!(
            out.contains("var d = 1;"),
            "classic scripts untouched: {out}"
        );
    }
}
