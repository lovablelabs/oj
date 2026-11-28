use crate::schema::*;

/// A `build.*` option, if the config has a `build` block.
fn build_opt<'a, T>(
    config: &'a OjConfig,
    f: impl FnOnce(&'a BuildConfig) -> Option<T>,
) -> Option<T> {
    config.build.as_ref().and_then(f)
}

/// A `true`/`false`/minifier-name flag: any string but `"false"` means on.
fn flag_on(v: &BoolOrString) -> bool {
    match v {
        BoolOrString::Bool(b) => *b,
        BoolOrString::Str(s) => s != "false",
    }
}

/// A manifest option: `true` (or `"true"`) writes `default`, a string names the
/// file, unset or `false` writes none.
fn manifest_name(v: Option<&BoolOrString>, default: &str) -> Option<String> {
    match v? {
        BoolOrString::Bool(false) => None,
        BoolOrString::Bool(true) => Some(default.to_string()),
        BoolOrString::Str(s) => match s.as_str() {
            "false" => None,
            "true" => Some(default.to_string()),
            _ => Some(s.clone()),
        },
    }
}

/// `build.sourcemap` resolved: Vite's `true` -> separate `.map` files, `"inline"`,
/// `"hidden"` (maps written, no `sourceMappingURL` comment), default off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sourcemap {
    Off,
    File,
    Inline,
    Hidden,
}

pub fn build_sourcemap(config: &OjConfig) -> Sourcemap {
    match build_opt(config, |b| b.sourcemap.as_ref()) {
        None => Sourcemap::Off,
        Some(BoolOrString::Bool(b)) => sourcemap_setting(&serde_json::Value::Bool(*b)),
        Some(BoolOrString::Str(s)) => sourcemap_setting(&serde_json::Value::String(s.clone())),
    }
}

/// A `sourcemap` setting's value: `true`, `false`, `"inline"` or `"hidden"`
/// (any other string means on).
fn sourcemap_setting(v: &serde_json::Value) -> Sourcemap {
    match v {
        serde_json::Value::Bool(true) => Sourcemap::File,
        serde_json::Value::String(s) => match s.as_str() {
            "inline" => Sourcemap::Inline,
            "hidden" => Sourcemap::Hidden,
            "false" => Sourcemap::Off,
            _ => Sourcemap::File,
        },
        _ => Sourcemap::Off,
    }
}

/// `environments.<env_name>.build.sourcemap`, a boolean or Vite's
/// `"inline"` / `"hidden"`; None when the environment leaves it unset.
pub fn environment_build_sourcemap(config: &OjConfig, env_name: &str) -> Option<Sourcemap> {
    config
        .environments
        .as_ref()
        .and_then(|e| e.get(env_name))
        .and_then(|e| e.get("build"))
        .and_then(|b| b.get("sourcemap"))
        .filter(|v| v.is_boolean() || v.is_string())
        .map(sourcemap_setting)
}

/// Vite's `json.stringify`: `"auto"` (its default) stringifies a module
/// over 10kB, `true` every one, `false` none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonStringify {
    #[default]
    Auto,
    True,
    False,
}

/// The `json` options rolldown's `builtin:vite-json` plugin takes
/// (`rolldown_plugin_vite_json`: `named_exports`, `stringify`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonOptions {
    pub named_exports: bool,
    pub stringify: JsonStringify,
}

impl Default for JsonOptions {
    fn default() -> Self {
        Self {
            named_exports: true,
            stringify: JsonStringify::Auto,
        }
    }
}

/// The config's `json` block as Vite resolves it: `namedExports` defaults
/// to true, `stringify` to `"auto"`.
pub fn json_options(config: &OjConfig) -> JsonOptions {
    let json = config.json.as_ref();
    JsonOptions {
        named_exports: json.and_then(|j| j.named_exports).unwrap_or(true),
        stringify: match json.and_then(|j| j.stringify.as_ref()) {
            Some(serde_json::Value::Bool(true)) => JsonStringify::True,
            Some(serde_json::Value::Bool(false)) => JsonStringify::False,
            _ => JsonStringify::Auto,
        },
    }
}

/// `build.minify`: Vite's default is on; a minifier name (`"oxc"`, `"esbuild"`,
/// `"terser"`) selects the tool in Vite and just means "on" here.
pub fn build_minify(config: &OjConfig) -> bool {
    build_opt(config, |b| b.minify.as_ref()).is_none_or(flag_on)
}

/// The minifier `build.minify` names. Vite's default (`true`, `"oxc"`) is
/// rolldown's own; `"esbuild"` minifies each chunk with esbuild's transform in
/// renderChunk (Vite's vite:esbuild-transpile), rolldown's minifier off;
/// `"terser"` is taken as rolldown's (no terser pass); `false` turns it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Minifier {
    Off,
    Oxc,
    Esbuild,
}

pub fn build_minifier(config: &OjConfig) -> Minifier {
    match build_opt(config, |b| b.minify.as_ref()) {
        None => Minifier::Oxc,
        Some(BoolOrString::Str(s)) if s == "esbuild" => Minifier::Esbuild,
        Some(v) if flag_on(v) => Minifier::Oxc,
        Some(_) => Minifier::Off,
    }
}

/// `build.assetsDir`, normalized to a `/`-separated outDir-relative directory
/// with no surrounding slashes (Vite's default is `assets`; an empty string
/// puts hashed files at the outDir root).
pub fn build_assets_dir(config: &OjConfig) -> String {
    let raw = build_opt(config, |b| b.assets_dir.as_deref()).unwrap_or("assets");
    raw.replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string()
}

/// `tail` under `build.assetsDir`, as Vite spells its default output patterns
/// (`path.posix.join(assetsDir, "[name]-[hash].js")`).
pub fn assets_dir_path(assets_dir: &str, tail: &str) -> String {
    if assets_dir.is_empty() {
        tail.to_string()
    } else {
        format!("{assets_dir}/{tail}")
    }
}

/// `build.manifest`: the manifest file name to write, if any (Vite writes none
/// by default; `true` means `.vite/manifest.json`).
pub fn build_manifest_name(config: &OjConfig) -> Option<String> {
    manifest_name(
        build_opt(config, |b| b.manifest.as_ref()),
        ".vite/manifest.json",
    )
}

/// `build.reportCompressedSize` (Vite default true).
pub fn build_report_compressed_size(config: &OjConfig) -> bool {
    build_opt(config, |b| b.report_compressed_size).unwrap_or(true)
}

/// `build.chunkSizeWarningLimit` in kB (Vite default 500).
pub fn build_chunk_size_warning_limit(config: &OjConfig) -> f64 {
    build_opt(config, |b| b.chunk_size_warning_limit).unwrap_or(500.0)
}

/// Vite 8's `'baseline-widely-available'` default target (constants.ts).
pub const BASELINE_WIDELY_AVAILABLE: &[&str] = &[
    "chrome111",
    "edge111",
    "firefox114",
    "safari16.4",
    "ios16.4",
];

/// Vite's legacy `'modules'` target.
pub const MODULES_TARGET: &[&str] = &["es2020", "edge88", "firefox78", "chrome87", "safari14"];

/// Expands Vite's named target presets to their browser lists.
fn expand_targets(raw: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for t in raw {
        match t.as_str() {
            "baseline-widely-available" => {
                out.extend(BASELINE_WIDELY_AVAILABLE.iter().map(|s| s.to_string()))
            }
            "modules" => out.extend(MODULES_TARGET.iter().map(|s| s.to_string())),
            _ => out.push(t),
        }
    }
    out
}

/// `build.target` as the engine list oxc lowers to, presets expanded; unset
/// means Vite's default baseline, and `false` (no lowering: Vite build.ts
/// hands rolldown no transform target) is None.
pub fn build_targets_opt(config: &OjConfig) -> Option<Vec<String>> {
    let raw = match build_opt(config, |b| b.target.as_ref()) {
        None => vec!["baseline-widely-available".into()],
        Some(target) => target.to_vec()?,
    };
    Some(expand_targets(raw))
}

/// [`build_targets_opt`] with `build.target: false` flattened to an empty
/// list. Callers that lower code should move to `build_targets_opt`, whose
/// None says "do not lower" apart from an empty engine list.
pub fn build_targets(config: &OjConfig) -> Vec<String> {
    build_targets_opt(config).unwrap_or_default()
}

/// `build.cssTarget` as an engine list for CSS lowering, presets expanded;
/// unset follows `build.target` (Vite build.ts `cssTarget ?? target`), and
/// `false` (its own or the inherited one) is None.
pub fn build_css_targets_opt(config: &OjConfig) -> Option<Vec<String>> {
    match build_opt(config, |b| b.css_target.as_ref()) {
        Some(raw) => raw.to_vec().map(expand_targets),
        None => build_targets_opt(config),
    }
}

/// [`build_css_targets_opt`] with `false` flattened to an empty list; see
/// [`build_targets`].
pub fn build_css_targets(config: &OjConfig) -> Vec<String> {
    build_css_targets_opt(config).unwrap_or_default()
}

/// `build.cssMinify` (Vite build.ts): unset follows `build.minify` for the
/// client and is on for a server (SSR) build; a minifier name means "on".
pub fn build_css_minify(config: &OjConfig, server: bool) -> bool {
    match build_opt(config, |b| b.css_minify.as_ref()) {
        None => server || build_minify(config),
        Some(v) => flag_on(v),
    }
}

fn module_preload(config: &OjConfig) -> Option<&serde_json::Value> {
    build_opt(config, |b| b.module_preload.as_ref())
}

/// Whether pages get `<link rel="modulepreload">` for their entry chunks' static
/// imports: on unless `build.modulePreload` is `false` (Vite's html plugin).
pub fn module_preload_links(config: &OjConfig) -> bool {
    !matches!(module_preload(config), Some(serde_json::Value::Bool(false)))
}

/// Whether page entries get Vite's modulepreload polyfill: on unless
/// `build.modulePreload` is `false` or `{ polyfill: false }`.
pub fn module_preload_polyfill(config: &OjConfig) -> bool {
    match module_preload(config) {
        Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::Object(o)) => {
            o.get("polyfill").and_then(|v| v.as_bool()) != Some(false)
        }
        _ => true,
    }
}

/// The first entry of a `rollupOptions.input` string, array or object.
fn first_input(input: Option<&serde_json::Value>) -> Option<String> {
    let first = match input? {
        serde_json::Value::String(s) => return Some(s.clone()),
        serde_json::Value::Array(a) => a.first(),
        serde_json::Value::Object(o) => o.values().next(),
        _ => None,
    };
    first.and_then(|v| v.as_str()).map(str::to_string)
}

/// The SSR entry `oj build` uses when none is given on the command line:
/// `build.ssr` as a path, or with `build.ssr: true` the `rollupOptions.input`
/// entry (Vite's contract).
pub fn build_ssr_entry(config: &OjConfig) -> Result<Option<String>, String> {
    match build_opt(config, |b| b.ssr.as_ref()) {
        None | Some(BoolOrString::Bool(false)) => Ok(None),
        Some(BoolOrString::Str(s)) => Ok(Some(s.clone())),
        Some(BoolOrString::Bool(true)) => {
            first_input(rolldown_options(config).and_then(|ro| ro.get("input")))
                .map(Some)
                .ok_or_else(|| {
                    "build.ssr: true needs the SSR entry in build.rollupOptions.input".to_string()
                })
        }
    }
}

/// `build.ssrManifest`: the manifest file name to write, if any.
pub fn ssr_manifest_name(config: &OjConfig) -> Option<String> {
    manifest_name(
        build_opt(config, |b| b.ssr_manifest.as_ref()),
        ".vite/ssr-manifest.json",
    )
}

/// `build.rolldownOptions`, else `build.rollupOptions`.
pub fn rolldown_options(config: &OjConfig) -> Option<&serde_json::Value> {
    build_opt(config, |b| {
        b.rolldown_options.as_ref().or(b.rollup_options.as_ref())
    })
}

/// `environments.<env_name>.input`, as written.
fn environment_input<'a>(config: &'a OjConfig, env_name: &str) -> Option<&'a serde_json::Value> {
    config
        .environments
        .as_ref()
        .and_then(|e| e.get(env_name))
        .and_then(|e| e.get("input"))
        .filter(|v| !v.is_null())
}

/// Vite 8's top-level `input` as the client environment sees it:
/// `environments.client.input`, else the top level's (config.ts fills the
/// client environment's from it).
fn client_input(config: &OjConfig) -> Option<&serde_json::Value> {
    environment_input(config, "client").or(config.input.as_ref().filter(|v| !v.is_null()))
}

/// Writes the build's entries into `build.rolldownOptions.input` where that
/// names none: the client environment's `input`, else the top-level
/// `input` (build.ts: `rolldownOptions.input || environment.config.input`).
/// Into the block [`rolldown_options`] returns (`rollupOptions` when only
/// that is written, a new `rolldownOptions` when neither is), so every
/// reader of the merged options sees the entries `vite build` bundles. The
/// loader and the vite.config adoption run it once the config is whole.
pub fn resolve_build_input(config: &mut OjConfig) {
    let Some(input) = client_input(config).cloned() else {
        return;
    };
    let build = config.build.get_or_insert_with(Default::default);
    let slot = if build.rolldown_options.is_none() && build.rollup_options.is_some() {
        &mut build.rollup_options
    } else {
        &mut build.rolldown_options
    };
    let options = slot.get_or_insert_with(|| serde_json::Value::Object(Default::default()));
    if let serde_json::Value::Object(o) = options {
        if !o.get("input").is_some_and(|v| !v.is_null()) {
            o.insert("input".to_string(), input);
        }
    }
}

/// The dep scan's entries when `optimizeDeps.entries` is unset, before the
/// html-glob fallback (Vite's computeEntries order): the client
/// environment's `input` (its own, else the top level's), else
/// `build.rolldownOptions.input` (else rollupOptions), as written (scan.ts:
/// `environment.config.input ?? build.rolldownOptions.input`).
pub fn build_inputs(config: &OjConfig) -> Vec<String> {
    let Some(input) =
        client_input(config).or_else(|| rolldown_options(config).and_then(|v| v.get("input")))
    else {
        return Vec::new();
    };
    match input {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        serde_json::Value::Object(o) => o
            .values()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

/// The output directory, defaulted to `dist`: `rollupOptions.output.dir`
/// when set (Vite build.ts spreads `output` over `{ dir: outDir }`, so it
/// wins, and getResolvedOutDirs empties it), else `build.outDir`. An
/// `output` array takes its first member's `dir` (Vite builds every member;
/// oj writes one bundle). The dep scan's html glob skips it too.
pub fn build_out_dir(config: &OjConfig) -> String {
    let output_dir = rolldown_options(config)
        .and_then(|ro| ro.get("output"))
        .and_then(|output| match output {
            serde_json::Value::Array(outputs) => outputs.first(),
            one => Some(one),
        })
        .and_then(|output| output.get("dir"))
        .and_then(|dir| dir.as_str())
        .filter(|dir| !dir.is_empty());
    match output_dir {
        Some(dir) => dir.to_string(),
        None => build_opt(config, |b| b.out_dir.as_ref())
            .cloned()
            .unwrap_or_else(|| "dist".to_string()),
    }
}

/// `build.manifest` of the `env_name` environment: its own
/// (`environments.<env_name>.build.manifest`) before the top level's, as
/// Vite resolves an environment's build options. The file to write, if any.
pub fn environment_manifest_name(config: &OjConfig, env_name: &str) -> Option<String> {
    let own = config
        .environments
        .as_ref()
        .and_then(|e| e.get(env_name))
        .and_then(|e| e.get("build"))
        .and_then(|b| b.get("manifest"));
    match own {
        Some(serde_json::Value::Bool(true)) => Some(".vite/manifest.json".to_string()),
        Some(serde_json::Value::Bool(false)) => None,
        Some(serde_json::Value::String(name)) => Some(name.clone()),
        _ => build_manifest_name(config),
    }
}

/// `environments.<env_name>.build.<field>` as a bool.
pub fn environment_build_bool(config: &OjConfig, env_name: &str, field: &str) -> Option<bool> {
    config
        .environments
        .as_ref()
        .and_then(|e| e.get(env_name))
        .and_then(|e| e.get("build"))
        .and_then(|b| b.get(field))
        .and_then(|v| v.as_bool())
}

#[cfg(test)]
mod build_option_defaults_tests {
    use super::*;

    fn cfg(json: &str) -> OjConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn json_options_follow_vites_defaults() {
        assert_eq!(json_options(&cfg("{}")), JsonOptions::default());
        let set = json_options(&cfg(r#"{"json":{"namedExports":false,"stringify":true}}"#));
        assert!(!set.named_exports);
        assert_eq!(set.stringify, JsonStringify::True);
        assert_eq!(
            json_options(&cfg(r#"{"json":{"stringify":false}}"#)).stringify,
            JsonStringify::False
        );
        assert_eq!(
            json_options(&cfg(r#"{"json":{"stringify":"auto"}}"#)).stringify,
            JsonStringify::Auto
        );
        let inject = cfg(r#"{"oxc":{"jsxInject":"import { h } from './h'"}}"#);
        assert_eq!(
            inject.jsx_inject().as_deref(),
            Some("import { h } from './h'")
        );
        let legacy = cfg(r#"{"esbuild":{"jsxInject":"import React from 'react'"}}"#);
        assert_eq!(
            legacy.jsx_inject().as_deref(),
            Some("import React from 'react'")
        );
        assert_eq!(cfg("{}").jsx_inject(), None);
    }

    #[test]
    fn environment_sourcemap_takes_vites_strings() {
        let env = |v: &str| {
            cfg(&format!(
                r#"{{"environments":{{"client":{{"build":{{"sourcemap":{v}}}}}}}}}"#
            ))
        };
        assert_eq!(
            environment_build_sourcemap(&env("true"), "client"),
            Some(Sourcemap::File)
        );
        assert_eq!(
            environment_build_sourcemap(&env("false"), "client"),
            Some(Sourcemap::Off)
        );
        assert_eq!(
            environment_build_sourcemap(&env("\"hidden\""), "client"),
            Some(Sourcemap::Hidden)
        );
        assert_eq!(
            environment_build_sourcemap(&env("\"inline\""), "client"),
            Some(Sourcemap::Inline)
        );
        assert_eq!(environment_build_sourcemap(&env("true"), "ssr"), None);
        assert_eq!(environment_build_sourcemap(&cfg("{}"), "client"), None);
    }

    #[test]
    fn sourcemap_accepts_bool_and_vite_strings() {
        assert_eq!(build_sourcemap(&cfg("{}")), Sourcemap::Off);
        assert_eq!(
            build_sourcemap(&cfg(r#"{"build":{"sourcemap":true}}"#)),
            Sourcemap::File
        );
        assert_eq!(
            build_sourcemap(&cfg(r#"{"build":{"sourcemap":false}}"#)),
            Sourcemap::Off
        );
        assert_eq!(
            build_sourcemap(&cfg(r#"{"build":{"sourcemap":"inline"}}"#)),
            Sourcemap::Inline
        );
        assert_eq!(
            build_sourcemap(&cfg(r#"{"build":{"sourcemap":"hidden"}}"#)),
            Sourcemap::Hidden
        );
    }

    #[test]
    fn minify_accepts_bool_and_minifier_names() {
        assert!(build_minify(&cfg("{}")));
        assert!(!build_minify(&cfg(r#"{"build":{"minify":false}}"#)));
        assert!(build_minify(&cfg(r#"{"build":{"minify":"terser"}}"#)));
        assert!(build_minify(&cfg(
            r#"{"build":{"minify":"esbuild","terserOptions":{"compress":{}}}}"#
        )));
    }

    #[test]
    fn target_expands_vite_presets_and_accepts_arrays() {
        assert_eq!(build_targets(&cfg("{}")), BASELINE_WIDELY_AVAILABLE);
        assert_eq!(
            build_targets(&cfg(r#"{"build":{"target":"es2015"}}"#)),
            vec!["es2015"]
        );
        assert_eq!(
            build_targets(&cfg(r#"{"build":{"target":"modules"}}"#)),
            MODULES_TARGET
        );
        assert_eq!(
            build_targets(&cfg(r#"{"build":{"target":["es2020","safari14"]}}"#)),
            vec!["es2020", "safari14"]
        );
    }

    /// Vite build.ts: `target: false` turns the lowering off (rolldown gets
    /// no transform target); `cssTarget` follows `target` unless set.
    #[test]
    fn target_false_loads_and_reads_as_none() {
        let off = cfg(r#"{"build":{"target":false}}"#);
        assert_eq!(off.build.as_ref().unwrap().target, Some(BuildTarget::Off));
        assert_eq!(build_targets_opt(&off), None);
        assert_eq!(
            build_css_targets_opt(&off),
            None,
            "cssTarget follows target"
        );
        assert!(
            build_targets(&off).is_empty(),
            "the flat reader has no engines"
        );
        assert_eq!(
            build_targets_opt(&cfg(r#"{"build":{"target":"es2015"}}"#)),
            Some(vec!["es2015".to_string()])
        );
        assert_eq!(
            build_targets_opt(&cfg("{}")),
            Some(build_targets(&cfg("{}"))),
            "unset is the baseline, through both readers"
        );
        let css_off = cfg(r#"{"build":{"target":"es2020","cssTarget":false}}"#);
        assert_eq!(
            build_targets_opt(&css_off),
            Some(vec!["es2020".to_string()])
        );
        assert_eq!(build_css_targets_opt(&css_off), None);
        let css_on = cfg(r#"{"build":{"target":false,"cssTarget":"safari14"}}"#);
        assert_eq!(build_targets_opt(&css_on), None);
        assert_eq!(
            build_css_targets_opt(&css_on),
            Some(vec!["safari14".to_string()])
        );
        let err = serde_json::from_str::<OjConfig>(r#"{"build":{"target":true}}"#).unwrap_err();
        assert!(err.to_string().contains("`true` names none"), "{err}");
    }

    /// `build.minify: "terser"` picks terser in Vite; oj has no terser pass and
    /// minifies with rolldown's own (oxc) minifier.
    #[test]
    fn terser_is_taken_as_oxc() {
        assert_eq!(
            build_minifier(&cfg(r#"{"build":{"minify":"terser"}}"#)),
            Minifier::Oxc
        );
        assert_eq!(
            build_minifier(&cfg(r#"{"build":{"minify":"esbuild"}}"#)),
            Minifier::Esbuild
        );
        assert_eq!(
            build_minifier(&cfg(r#"{"build":{"minify":false}}"#)),
            Minifier::Off
        );
    }

    #[test]
    fn module_preload_polyfill_defaults_on() {
        assert!(module_preload_polyfill(&cfg("{}")));
        assert!(!module_preload_polyfill(&cfg(
            r#"{"build":{"modulePreload":false}}"#
        )));
        assert!(!module_preload_polyfill(&cfg(
            r#"{"build":{"modulePreload":{"polyfill":false}}}"#
        )));
        assert!(module_preload_polyfill(&cfg(
            r#"{"build":{"modulePreload":{"polyfill":true}}}"#
        )));
        assert!(module_preload_links(&cfg("{}")));
        assert!(!module_preload_links(&cfg(
            r#"{"build":{"modulePreload":false}}"#
        )));
        assert!(
            module_preload_links(&cfg(r#"{"build":{"modulePreload":{"polyfill":false}}}"#)),
            "polyfill off still links"
        );
    }

    #[test]
    fn build_inputs_takes_every_rollup_input_shape() {
        assert_eq!(
            build_inputs(&cfg(
                r#"{"build":{"rollupOptions":{"input":"src/main.ts"}}}"#
            )),
            vec!["src/main.ts"]
        );
        assert_eq!(
            build_inputs(&cfg(
                r#"{"build":{"rolldownOptions":{"input":["a.ts","b.ts"]}}}"#
            )),
            vec!["a.ts", "b.ts"]
        );
        assert_eq!(
            build_inputs(&cfg(
                r#"{"build":{"rollupOptions":{"input":{"main":"m.ts","admin":"ad.ts"}}}}"#
            )),
            vec!["m.ts", "ad.ts"]
        );
        assert!(build_inputs(&cfg("{}")).is_empty());
    }

    #[test]
    fn build_out_dir_defaults_to_dist() {
        assert_eq!(build_out_dir(&cfg("{}")), "dist");
        assert_eq!(build_out_dir(&cfg(r#"{"build":{"outDir":"out"}}"#)), "out");
    }

    /// Vite build.ts: `{ dir: outDir, ...output }`, so `output.dir` wins over
    /// `build.outDir` (and getResolvedOutDirs empties it).
    #[test]
    fn rollup_output_dir_wins_over_out_dir() {
        assert_eq!(
            build_out_dir(&cfg(
                r#"{"build":{"outDir":"a","rollupOptions":{"output":{"dir":"b"}}}}"#
            )),
            "b"
        );
        assert_eq!(
            build_out_dir(&cfg(
                r#"{"build":{"outDir":"a","rollupOptions":{"output":{"dir":"b"}},"rolldownOptions":{"output":{"dir":"c"}}}}"#
            )),
            "c",
            "rolldownOptions before rollupOptions"
        );
        assert_eq!(
            build_out_dir(&cfg(
                r#"{"build":{"outDir":"a","rollupOptions":{"output":[{"dir":"b"},{"dir":"c"}]}}}"#
            )),
            "b",
            "an output array's first member"
        );
        assert_eq!(
            build_out_dir(&cfg(
                r#"{"build":{"outDir":"a","rollupOptions":{"output":{"format":"es"}}}}"#
            )),
            "a",
            "no output.dir: outDir stands"
        );
        assert_eq!(
            build_out_dir(&cfg(r#"{"build":{"rollupOptions":{"output":{"dir":""}}}}"#)),
            "dist",
            "an empty dir is unset, as `dir ?` reads it"
        );
    }

    #[test]
    fn empty_out_dir_parses() {
        assert_eq!(
            cfg(r#"{"build":{"emptyOutDir":false}}"#)
                .build
                .unwrap()
                .empty_out_dir,
            Some(false)
        );
        assert_eq!(cfg("{}").build.and_then(|b| b.empty_out_dir), None);
    }
}

#[cfg(test)]
mod build_manifest_css_minify_tests {
    use super::*;

    fn cfg(json: &str) -> OjConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn the_top_level_input_feeds_the_rolldown_options_and_the_dep_scan() {
        // The build's entries (build.ts): rolldownOptions.input, else the
        // client environment's input, else the top level's.
        let mut top = cfg(r#"{"input":{"a":"a.js","b":"b.html"}}"#);
        resolve_build_input(&mut top);
        assert_eq!(
            rolldown_options(&top).and_then(|ro| ro.get("input")),
            Some(&serde_json::json!({"a":"a.js","b":"b.html"}))
        );
        assert_eq!(
            build_inputs(&top),
            vec!["a.js".to_string(), "b.html".to_string()]
        );

        let mut list = cfg(r#"{"input":["a.js","b.js"]}"#);
        resolve_build_input(&mut list);
        assert_eq!(
            build_inputs(&list),
            vec!["a.js".to_string(), "b.js".to_string()]
        );

        let mut one = cfg(r#"{"input":"only.html","build":{"rollupOptions":{"output":{}}}}"#);
        resolve_build_input(&mut one);
        assert_eq!(
            rolldown_options(&one),
            Some(&serde_json::json!({"output":{},"input":"only.html"})),
            "a rollupOptions block alone takes the entries"
        );

        let mut env = cfg(r#"{"input":"top.js","environments":{"client":{"input":"client.js"}}}"#);
        resolve_build_input(&mut env);
        assert_eq!(
            rolldown_options(&env).and_then(|ro| ro.get("input")),
            Some(&serde_json::json!("client.js")),
            "the client environment's own input comes before the top level's"
        );

        let mut written =
            cfg(r#"{"input":"top.js","build":{"rolldownOptions":{"input":{"main":"main.js"}}}}"#);
        resolve_build_input(&mut written);
        assert_eq!(
            rolldown_options(&written).and_then(|ro| ro.get("input")),
            Some(&serde_json::json!({"main":"main.js"})),
            "rolldownOptions.input wins the build"
        );
        // The dep scan reads the environment's input first (scan.ts).
        assert_eq!(build_inputs(&written), vec!["top.js".to_string()]);

        let mut none = cfg(r#"{"build":{"outDir":"out"}}"#);
        resolve_build_input(&mut none);
        assert_eq!(rolldown_options(&none), None, "nothing to fill in");
        assert!(build_inputs(&none).is_empty());
        let mut null = cfg(r#"{"input":null}"#);
        resolve_build_input(&mut null);
        assert_eq!(rolldown_options(&null), None);
    }

    #[test]
    fn an_environments_manifest_comes_before_the_top_levels() {
        let cfg = |json: &str| -> OjConfig { serde_json::from_str(json).unwrap() };
        let own = cfg(r#"{"environments":{"client":{"build":{"manifest":true}}}}"#);
        assert_eq!(
            environment_manifest_name(&own, "client").as_deref(),
            Some(".vite/manifest.json")
        );
        assert_eq!(environment_manifest_name(&own, "ssr"), None);
        let off = cfg(
            r#"{"build":{"manifest":"m.json"},"environments":{"client":{"build":{"manifest":false}}}}"#,
        );
        assert_eq!(environment_manifest_name(&off, "client"), None);
        assert_eq!(
            environment_manifest_name(&off, "ssr").as_deref(),
            Some("m.json")
        );
    }

    #[test]
    fn manifest_css_minify_and_assets_dir_follow_vite_defaults() {
        let cfg = OjConfig::default();
        assert_eq!(
            build_manifest_name(&cfg),
            None,
            "Vite writes no manifest by default"
        );
        assert!(
            build_css_minify(&cfg, false),
            "cssMinify defaults to minify (on)"
        );
        assert_eq!(build_assets_dir(&cfg), "assets");
        assert!(build_report_compressed_size(&cfg));
        assert_eq!(build_chunk_size_warning_limit(&cfg), 500.0);

        let cfg: OjConfig = serde_json::from_str(
            r#"{"build":{"manifest":true,"minify":false,"assetsDir":"/static/","chunkSizeWarningLimit":1000,"reportCompressedSize":false}}"#,
        )
        .unwrap();
        assert_eq!(
            build_manifest_name(&cfg).as_deref(),
            Some(".vite/manifest.json")
        );
        assert!(
            !build_css_minify(&cfg, false),
            "cssMinify unset follows minify: false"
        );
        assert_eq!(build_assets_dir(&cfg), "static");
        assert_eq!(build_chunk_size_warning_limit(&cfg), 1000.0);
        assert!(!build_report_compressed_size(&cfg));

        let cfg: OjConfig = serde_json::from_str(
            r#"{"build":{"manifest":"meta/m.json","minify":false,"cssMinify":"lightningcss","ssrManifest":"true"}}"#,
        )
        .unwrap();
        assert_eq!(build_manifest_name(&cfg).as_deref(), Some("meta/m.json"));
        assert!(
            build_css_minify(&cfg, false),
            "an explicit cssMinify is independent of minify"
        );
        assert_eq!(
            ssr_manifest_name(&cfg).as_deref(),
            Some(".vite/ssr-manifest.json")
        );
    }
}
