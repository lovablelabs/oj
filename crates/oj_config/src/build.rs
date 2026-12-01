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

/// A manifest option: `true` writes `default`, a string names the file
/// (manifest.ts: `typeof manifest === 'string' ? manifest : default`, so
/// `--manifest false` reaches Vite as the string `"false"` and names the
/// file `false`), unset or `false` writes none.
fn manifest_name(v: Option<&BoolOrString>, default: &str) -> Option<String> {
    match v? {
        BoolOrString::Bool(false) => None,
        BoolOrString::Bool(true) => Some(default.to_string()),
        BoolOrString::Str(s) => Some(s.clone()),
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

/// The entries of a rolldown `input` (a string, a list or `{ name: path }`),
/// each with its name: an object's key, else the path's file stem.
fn input_entries(input: &serde_json::Value) -> Vec<(String, String)> {
    let stem = |p: &str| {
        std::path::Path::new(p)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("index")
            .to_string()
    };
    match input {
        serde_json::Value::String(s) => vec![(stem(s), s.clone())],
        serde_json::Value::Array(list) => list
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| (stem(s), s.to_string()))
            .collect(),
        serde_json::Value::Object(map) => map
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect(),
        _ => Vec::new(),
    }
}

/// The SSR entries `oj build` builds when `build.ssr` is set, each with its
/// name (the chunk's `[name]`): a path, named by its stem; or with
/// `build.ssr: true` every entry of `rollupOptions.input`, else of the
/// top-level `input` (build.ts: `options.rolldownOptions.input ||
/// topLevelInput`), where Vite's `index.html` default is refused as an SSR
/// entry.
pub fn build_ssr_entries(config: &OjConfig) -> Result<Option<Vec<(String, String)>>, String> {
    match build_opt(config, |b| b.ssr.as_ref()) {
        None | Some(BoolOrString::Bool(false)) => Ok(None),
        Some(BoolOrString::Str(s)) => {
            Ok(Some(input_entries(&serde_json::Value::String(s.clone()))))
        }
        Some(BoolOrString::Bool(true)) => {
            let entries = rolldown_options(config)
                .and_then(|ro| ro.get("input"))
                .filter(|v| !v.is_null())
                .or(config.input.as_ref())
                .map(input_entries)
                .unwrap_or_default();
            if entries.is_empty() {
                return Err(
                    "rolldownOptions.input should not be an html file when building for SSR. Please specify a dedicated SSR entry."
                        .to_string(),
                );
            }
            Ok(Some(entries))
        }
    }
}

/// The first of [`build_ssr_entries`], as a path.
pub fn build_ssr_entry(config: &OjConfig) -> Result<Option<String>, String> {
    Ok(build_ssr_entries(config)?.and_then(|entries| entries.into_iter().next().map(|(_, p)| p)))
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

/// Vite 8's top-level `input` as the client environment sees it: the top
/// level's MERGED with `environments.client.input` (config.ts: the client
/// environment's defaults carry `input: config.input`, and mergeConfig
/// joins the two with [`merge_input`]).
fn client_input(config: &OjConfig) -> Option<serde_json::Value> {
    merge_input(
        config.input.as_ref().filter(|v| !v.is_null()),
        environment_input(config, "client"),
    )
}

/// Vite's `mergeInput` (utils.ts): two strings make a list, a list and a
/// string or list concatenate, and an object (`{ name: file }`) takes the
/// other side's entries over it, a string or list normalized to an object
/// keyed by each file's stem (`normalizeToInputObject`).
fn merge_input(
    a: Option<&serde_json::Value>,
    b: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    use serde_json::Value;
    let (a, b) = match (a, b) {
        (None, b) => return b.cloned(),
        (a, None) => return a.cloned(),
        (Some(a), Some(b)) => (a, b),
    };
    let list = |v: &Value| -> Option<Vec<Value>> {
        match v {
            Value::String(_) => Some(vec![v.clone()]),
            Value::Array(items) => Some(items.clone()),
            _ => None,
        }
    };
    if let (Some(mut left), Some(right)) = (list(a), list(b)) {
        left.extend(right);
        return Some(Value::Array(left));
    }
    let object = |v: &Value| -> serde_json::Map<String, Value> {
        match v {
            Value::Object(o) => o.clone(),
            _ => list(v)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|entry| {
                    let file = entry.as_str()?.to_string();
                    let stem = std::path::Path::new(&file)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| file.clone());
                    Some((stem, Value::String(file)))
                })
                .collect(),
        }
    };
    let mut merged = object(a);
    merged.extend(object(b));
    Some(Value::Object(merged))
}

/// Vite's `build.emitAssets` for the ssr environment, as the builder
/// resolves it (config.ts: a `build.ssrEmitAssets` the config wrote
/// overrides the environment's own `build.emitAssets`, `false` included;
/// without one the environment's own setting, else the top-level `build`
/// every environment inherits, else off for a server). A vite.config's
/// extraction writes the resolved answer into
/// `environments.ssr.build.emitAssets` and never a top-level
/// `ssrEmitAssets`, so the order serves both sources.
pub fn ssr_emit_assets(config: &OjConfig) -> bool {
    build_opt(config, |b| b.ssr_emit_assets)
        .or_else(|| environment_build_bool(config, "ssr", "emitAssets"))
        .or_else(|| build_opt(config, |b| b.emit_assets))
        .unwrap_or(false)
}

/// Writes the build's entries into `build.rolldownOptions.input` where that
/// names none: the client environment's `input`, else the top-level
/// `input` (build.ts: `rolldownOptions.input || environment.config.input`).
/// Into the block [`rolldown_options`] returns (`rollupOptions` when only
/// that is written, a new `rolldownOptions` when neither is), so every
/// reader of the merged options sees the entries `vite build` bundles. The
/// loader and the vite.config adoption run it once the config is whole.
pub fn resolve_build_input(config: &mut OjConfig) {
    let Some(input) = client_input(config) else {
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
    let Some(input) = client_input(config).or_else(|| {
        rolldown_options(config)
            .and_then(|v| v.get("input"))
            .cloned()
    }) else {
        return Vec::new();
    };
    match &input {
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
    environment_build_field(config, env_name, field).and_then(|v| v.as_bool())
}

/// `environments.<env_name>.build.<field>` as written, or as the resolved
/// value the extraction carries.
fn environment_build_field<'a>(
    config: &'a OjConfig,
    env_name: &str,
    field: &str,
) -> Option<&'a serde_json::Value> {
    config
        .environments
        .as_ref()
        .and_then(|e| e.get(env_name))
        .and_then(|e| e.get("build"))
        .and_then(|b| b.get(field))
}

/// `environments.<env_name>.build.<field>` as a `true`/`false`/name flag
/// (`minify`, `cssMinify`).
fn environment_build_flag(config: &OjConfig, env_name: &str, field: &str) -> Option<BoolOrString> {
    match environment_build_field(config, env_name, field)? {
        serde_json::Value::Bool(b) => Some(BoolOrString::Bool(*b)),
        serde_json::Value::String(s) => Some(BoolOrString::Str(s.clone())),
        _ => None,
    }
}

/// `environments.<env_name>.build.target` / `cssTarget`: an engine string, a
/// list of them, or `false`; anything else is unset.
fn environment_build_target(config: &OjConfig, env_name: &str, field: &str) -> Option<BuildTarget> {
    let value = environment_build_field(config, env_name, field)?;
    serde_json::from_value(value.clone()).ok()
}

/// `build.target` of the `env_name` environment: its own
/// (`environments.<name>.build.target`), else the top level's, as the
/// engine list oxc lowers to (see [`build_targets_opt`]); `false` is None.
/// Vite resolves each environment's build options over the top level's
/// (config.ts), so an environment lowers to its own target where it names
/// one.
pub fn environment_build_targets_opt(config: &OjConfig, env_name: &str) -> Option<Vec<String>> {
    match environment_build_target(config, env_name, "target") {
        Some(target) => Some(expand_targets(target.to_vec()?)),
        None => build_targets_opt(config),
    }
}

/// `build.cssTarget` of the `env_name` environment: its own, else the top
/// level's; unset follows the environment's `build.target` (Vite build.ts
/// `cssTarget ?? target`, per environment). `false` is None.
pub fn environment_css_targets_opt(config: &OjConfig, env_name: &str) -> Option<Vec<String>> {
    let own = environment_build_target(config, env_name, "cssTarget")
        .or_else(|| build_opt(config, |b| b.css_target.clone()));
    match own {
        Some(target) => Some(expand_targets(target.to_vec()?)),
        None => environment_build_targets_opt(config, env_name),
    }
}

/// [`environment_css_targets_opt`] with `false` flattened to an empty list;
/// see [`build_targets`].
pub fn environment_css_targets(config: &OjConfig, env_name: &str) -> Vec<String> {
    environment_css_targets_opt(config, env_name).unwrap_or_default()
}

/// Whether the `env_name` environment's `build.minify` is on: its own, else
/// the top level's, else Vite's default (on).
pub fn environment_build_minify(config: &OjConfig, env_name: &str) -> bool {
    match environment_build_flag(config, env_name, "minify") {
        Some(v) => flag_on(&v),
        None => build_minify(config),
    }
}

/// `build.cssMinify` of the `env_name` environment: its own, else the top
/// level's; unset is on for a server environment (`server`) and follows the
/// environment's `build.minify` otherwise (Vite build.ts, per environment).
pub fn environment_css_minify(config: &OjConfig, env_name: &str, server: bool) -> bool {
    let own = environment_build_flag(config, env_name, "cssMinify")
        .or_else(|| build_opt(config, |b| b.css_minify.clone()));
    match own {
        Some(v) => flag_on(&v),
        None => server || environment_build_minify(config, env_name),
    }
}

/// `build.cssCodeSplit` of the `env_name` environment: its own, else the
/// top level's, else Vite's default (true: each chunk gets its own CSS).
pub fn environment_css_code_split(config: &OjConfig, env_name: &str) -> bool {
    environment_build_bool(config, env_name, "cssCodeSplit")
        .or_else(|| build_opt(config, |b| b.css_code_split))
        .unwrap_or(true)
}

/// `build.emptyOutDir` of the `env_name` environment: its own, else the top
/// level's; None is Vite's "empty an outDir inside the root".
pub fn environment_empty_out_dir(config: &OjConfig, env_name: &str) -> Option<bool> {
    environment_build_bool(config, env_name, "emptyOutDir")
        .or_else(|| build_opt(config, |b| b.empty_out_dir))
}

/// Whether `experimental.renderBuiltUrl` is a function the plugin host
/// holds: a build then asks it for every output file's URL (Vite's
/// toOutputFilePathInJS and toOutputFilePathWithoutRuntime).
pub fn render_built_url_fn(config: &OjConfig) -> bool {
    config
        .experimental
        .as_ref()
        .and_then(|e| e.render_built_url_fn)
        .unwrap_or(false)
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
            Some(&serde_json::json!(["top.js", "client.js"])),
            "the client environment's own input is merged after the top level's (Vite's mergeInput)"
        );
        assert_eq!(
            build_inputs(&env),
            vec!["top.js".to_string(), "client.js".to_string()]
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
    fn the_client_input_merges_as_vites_merge_input() {
        let j = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        let m = |a: &str, b: &str| merge_input(Some(&j(a)), Some(&j(b)));
        assert_eq!(m(r#""a.js""#, r#""b.js""#), Some(j(r#"["a.js","b.js"]"#)));
        assert_eq!(
            m(r#"["a.js"]"#, r#"["b.js","c.js"]"#),
            Some(j(r#"["a.js","b.js","c.js"]"#))
        );
        assert_eq!(m(r#"["a.js"]"#, r#""b.js""#), Some(j(r#"["a.js","b.js"]"#)));
        assert_eq!(m(r#""a.js""#, r#"["b.js"]"#), Some(j(r#"["a.js","b.js"]"#)));
        assert_eq!(
            m(
                r#"{"a":"a.js","shared":"x.js"}"#,
                r#"{"b":"b.js","shared":"y.js"}"#
            ),
            Some(j(r#"{"a":"a.js","shared":"y.js","b":"b.js"}"#)),
            "objects merge, the client's entries winning"
        );
        assert_eq!(
            m(r#"{"a":"a.js"}"#, r#""src/b.html""#),
            Some(j(r#"{"a":"a.js","b":"src/b.html"}"#)),
            "a file joins an object under its stem"
        );
        assert_eq!(
            m(r#"["src/a.js"]"#, r#"{"b":"b.js"}"#),
            Some(j(r#"{"a":"src/a.js","b":"b.js"}"#))
        );
        assert_eq!(
            merge_input(None, Some(&j(r#""b.js""#))),
            Some(j(r#""b.js""#))
        );
        assert_eq!(
            merge_input(Some(&j(r#""a.js""#)), None),
            Some(j(r#""a.js""#))
        );
        assert_eq!(merge_input(None, None), None);
    }

    #[test]
    fn ssr_emit_assets_follows_the_builders_precedence() {
        let cfg = |json: &str| -> OjConfig { serde_json::from_str(json).unwrap() };
        assert!(
            !ssr_emit_assets(&OjConfig::default()),
            "off for a server by default"
        );
        assert!(
            ssr_emit_assets(&cfg(r#"{"build":{"emitAssets":true}}"#)),
            "the top level is inherited"
        );
        assert!(
            ssr_emit_assets(&cfg(
                r#"{"environments":{"ssr":{"build":{"emitAssets":true}}}}"#
            )),
            "the environment's own declaration (or the extractor's resolved answer)"
        );
        assert!(
            !ssr_emit_assets(&cfg(
                r#"{"build":{"ssrEmitAssets":false},"environments":{"ssr":{"build":{"emitAssets":true}}}}"#
            )),
            "ssrEmitAssets overrides the environment, false included"
        );
        assert!(
            ssr_emit_assets(&cfg(
                r#"{"build":{"ssrEmitAssets":true,"emitAssets":false}}"#
            )),
            "ssrEmitAssets wins over the top-level emitAssets"
        );
        assert!(
            !ssr_emit_assets(&cfg(
                r#"{"build":{"emitAssets":true},"environments":{"ssr":{"build":{"emitAssets":false}}}}"#
            )),
            "the environment's own false stands over the inherited true"
        );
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
        // manifest.ts: `typeof manifest === 'string' ? manifest : default`,
        // so the string `"true"` names the file (Vite writes `dist/true`).
        assert_eq!(ssr_manifest_name(&cfg).as_deref(), Some("true"));
    }
}
#[cfg(test)]
mod environment_build_option_tests {
    use super::*;

    fn cfg(json: &str) -> OjConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn an_environments_own_target_css_target_and_css_minify_win_over_the_top_levels() {
        let c = cfg(
            r#"{"build":{"target":"es2018","cssTarget":"chrome100","minify":false},
                "environments":{"ssr":{"build":{"target":"esnext","cssTarget":false,"cssMinify":false}},
                                "client":{"build":{"minify":true}}}}"#,
        );
        assert_eq!(
            environment_build_targets_opt(&c, "ssr"),
            Some(vec!["esnext".to_string()])
        );
        assert_eq!(
            environment_build_targets_opt(&c, "client"),
            Some(vec!["es2018".to_string()])
        );
        assert_eq!(
            environment_css_targets_opt(&c, "ssr"),
            None,
            "cssTarget: false lowers nothing"
        );
        assert_eq!(
            environment_css_targets(&c, "client"),
            vec!["chrome100".to_string()]
        );
        assert!(
            !environment_css_minify(&c, "ssr", true),
            "the ssr environment's own cssMinify"
        );
        assert!(
            environment_css_minify(&c, "client", false),
            "follows the client's own minify"
        );
        assert!(
            !environment_css_minify(&c, "worker", false),
            "follows the top level's minify"
        );
        assert!(
            environment_css_minify(&c, "worker", true),
            "a server environment minifies by default"
        );
    }

    #[test]
    fn an_environments_css_target_follows_its_own_target_before_the_top_levels() {
        let c = cfg(
            r#"{"build":{"target":"es2018"},"environments":{"ssr":{"build":{"target":"node22"}}}}"#,
        );
        assert_eq!(
            environment_css_targets(&c, "ssr"),
            vec!["node22".to_string()]
        );
        assert_eq!(
            environment_css_targets(&c, "client"),
            vec!["es2018".to_string()]
        );
        let top = cfg(
            r#"{"build":{"cssTarget":"chrome120"},"environments":{"ssr":{"build":{"target":"node22"}}}}"#,
        );
        assert_eq!(
            environment_css_targets(&top, "ssr"),
            vec!["chrome120".to_string()],
            "the top level's cssTarget is every environment's default"
        );
        assert_eq!(
            environment_build_targets_opt(&cfg("{}"), "ssr"),
            build_targets_opt(&cfg("{}")),
            "the baseline otherwise"
        );
    }

    #[test]
    fn css_code_split_and_empty_out_dir_read_the_environment_first() {
        let c = cfg(r#"{"build":{"cssCodeSplit":true,"emptyOutDir":true},
                "environments":{"ssr":{"build":{"cssCodeSplit":false,"emptyOutDir":false}}}}"#);
        assert!(!environment_css_code_split(&c, "ssr"));
        assert!(environment_css_code_split(&c, "client"));
        assert_eq!(environment_empty_out_dir(&c, "ssr"), Some(false));
        assert_eq!(environment_empty_out_dir(&c, "client"), Some(true));
        assert_eq!(environment_empty_out_dir(&cfg("{}"), "client"), None);
        assert!(environment_css_code_split(&cfg("{}"), "client"));
    }

    #[test]
    fn render_built_url_is_a_function_only_when_the_extraction_says_so() {
        assert!(!render_built_url_fn(&cfg("{}")));
        assert!(!render_built_url_fn(&cfg(r#"{"experimental":{}}"#)));
        assert!(render_built_url_fn(&cfg(
            r#"{"experimental":{"renderBuiltUrlFn":true}}"#
        )));
    }
}
