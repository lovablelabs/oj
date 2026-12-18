// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OjConfig {
    pub root: Option<String>,
    /// A default mode named by the config file itself (Vite's `mode` option);
    /// the CLI's `--mode` wins over it.
    pub mode: Option<String>,
    pub base: Option<String>,
    /// Vite 8's top-level `input`: the build's entries (a string, list or
    /// name-to-file object) when `build.rolldownOptions.input` names none.
    /// See `resolve_build_input`.
    pub input: Option<serde_json::Value>,
    /// Vite's `publicDir`: a directory (default `public`), or `false` for no
    /// public directory at all. See `public_dir`.
    pub public_dir: Option<BoolOrString>,
    /// Vite's `cacheDir`, where its optimizer writes the pre-bundles whose
    /// URLs a page may name (default `node_modules/.vite` under the nearest
    /// package.json). See `cache_dir`.
    pub cache_dir: Option<String>,
    pub server: Option<ServerConfig>,
    pub resolve: Option<ResolveConfig>,
    /// The user-authored top-level `resolve` (the extractor's `rawResolve`).
    /// `resolve` above is Vite's resolved one, whose conditions are the client
    /// environment's; this runtime-neutral list is what Node SSR adds to its
    /// defaults for a runner-backed ssr environment. See `node_server_conditions`.
    pub raw_resolve: Option<ResolveConfig>,
    pub css: Option<CssConfig>,
    pub define: Option<BTreeMap<String, serde_json::Value>>,
    pub env_prefix: Option<StringOrList>,
    /// Vite's `envDir`: the directory the mode's `.env` files are read
    /// from (default the root), or `false` for no env files at all. See
    /// `env_dir`.
    pub env_dir: Option<BoolOrString>,
    /// Vite's deprecated `envFile: false`, the older spelling of
    /// `envDir: false` (config.ts maps one to the other). See `env_dir`.
    pub env_file: Option<bool>,
    pub build: Option<BuildConfig>,
    /// Vite's `experimental` block, the parts a build honors.
    pub experimental: Option<ExperimentalConfig>,
    pub preview: Option<PreviewConfig>,
    /// Vite's `appType`: `spa` (default, html fallback to index.html), `mpa`
    /// (no SPA fallback) or `custom`.
    pub app_type: Option<String>,
    pub virtual_modules: Option<BTreeMap<String, String>>,
    pub environments: Option<BTreeMap<String, serde_json::Value>>,
    pub optimize_deps: Option<OptimizeDepsConfig>,
    /// Vite's `oxc` block (`oxc.jsx.{runtime,importSource,pragma,pragmaFrag}`);
    /// kept opaque because Vite also admits `oxc: false`. See `jsx_settings`.
    pub oxc: Option<serde_json::Value>,
    /// Vite <=7's `esbuild` block (`jsx`, `jsxImportSource`, `jsxFactory`,
    /// `jsxFragment`); opaque for the same reason. See `jsx_settings`.
    pub esbuild: Option<serde_json::Value>,
    /// Vite's `ssr` block (`noExternal`, `external`, `target`); opaque because
    /// entries may be strings, globs, RegExps (extracted as `{ regex }`) or
    /// `true`. See `ssr_externals`.
    pub ssr: Option<serde_json::Value>,
    /// Vite's `html` block (`cspNonce`).
    pub html: Option<HtmlConfig>,
    /// Vite's `json` block (`namedExports`, `stringify`); see `json_options`.
    pub json: Option<JsonConfig>,
    /// Vite's `worker` block: `format` (see [`WorkerConfig`]).
    pub worker: Option<WorkerConfig>,
    /// Vite's `assetsInclude`: files beyond the known asset types whose
    /// import is their URL. String globs (resolved against the root) and
    /// RegExps (extracted as `{ regex, flags }`, tested against the file's
    /// absolute path), as Vite's createFilter takes them.
    pub assets_include: Option<Vec<serde_json::Value>>,
    pub legacy: Option<LegacyConfig>,
    /// How many of a vite.config's plugins the plugin host would run, from
    /// extraction (not a config key). `Some(0)`: no host is needed.
    #[serde(skip)]
    pub vite_active_plugins: Option<usize>,
    /// The prefixed env the config and its plugins' config() hooks wrote
    /// while loading, from extraction (not a config key): Vite's
    /// import.meta.env carries process.env as it stands once the config has
    /// run, so a value computed at load time (a git sha read into a VITE_
    /// var) reaches the modules.
    #[serde(skip)]
    pub vite_env_delta: Vec<(String, String)>,
    /// The config's `@stylexjs/unplugin`, from extraction (not a config key):
    /// `{ options }`, the object its `stylex.vite(...)` call received.
    #[serde(skip)]
    pub vite_stylex: Option<serde_json::Value>,
    /// The paths TanStack Start's router generator ran with when the app's
    /// config resolved, from extraction (not a config key). See
    /// `start_route_tree`.
    #[serde(skip)]
    pub vite_start_router: Option<crate::StartRouterPaths>,
    /// The import protection options `tanstackStart()` was validated with,
    /// from extraction (not a config key), in the shape
    /// `recordStartImportProtection` writes.
    #[serde(skip)]
    pub vite_start_import_protection: Option<serde_json::Value>,
    /// The config has a source-tags plugin (TanStack Devtools', or
    /// lovable-tagger's) and what it ignores, from extraction (not a config
    /// key): oj tags the elements itself in a development serve
    /// (oj_compiler's source_tags).
    #[serde(skip)]
    pub vite_source_tags: Option<SourceTagsFact>,
    /// The config lists `@vitejs/plugin-react` (its `vite:react-refresh`
    /// plugin), from extraction (not a config key): a Start dev bundle on
    /// no plugin host wires React Fast Refresh on its own.
    #[serde(skip)]
    pub vite_react_refresh: bool,
}

/// What a config's source-tags plugin was asked (native-plugins.mjs
/// `isSourceTagsPlugin`, vite-extract.mjs `sourceTagsOf`).
#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SourceTagsFact {
    /// It leaves a file that uses react-three-fiber alone (its `ignore.files`).
    pub ignore_react_three: bool,
}

/// Vite's `worker` block, the part a build's worker bundles take.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkerConfig {
    /// `worker.format`: "iife" (Vite's default), a classic script wrapped in
    /// a function, or "es", a module. See [`worker_is_module`].
    pub format: Option<String>,
    /// `worker.rolldownOptions` (`worker.rollupOptions` before it), as
    /// written: the options Vite's bundleWorkerEntry spreads into a worker's
    /// own bundle, its `output` (file name patterns) spread into the
    /// generate call. See [`worker_rolldown_options`].
    pub rolldown_options: Option<serde_json::Value>,
    pub rollup_options: Option<serde_json::Value>,
}

/// A build's `worker.rolldownOptions` (else `worker.rollupOptions`), as
/// Vite's worker plugin reads `config.worker.rolldownOptions` (its resolved
/// config aliases the older name).
pub fn worker_rolldown_options(config: &OjConfig) -> Option<&serde_json::Value> {
    let worker = config.worker.as_ref()?;
    worker
        .rolldown_options
        .as_ref()
        .or(worker.rollup_options.as_ref())
        .filter(|v| v.is_object())
}

/// Whether a build's worker bundles are modules: `worker.format: "es"`.
/// Vite's default, "iife", bundles a worker as one classic script, started
/// without `type: "module"`, its `import.meta` rewritten.
pub fn worker_is_module(config: &OjConfig) -> bool {
    config
        .worker
        .as_ref()
        .and_then(|w| w.format.as_deref())
        .is_some_and(|f| f == "es")
}

impl OjConfig {
    /// Vite's `oxc.jsxInject` (its `esbuild.jsxInject` before it): the
    /// text the transform prepends to every module it lowers.
    pub fn jsx_inject(&self) -> Option<String> {
        [self.oxc.as_ref(), self.esbuild.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|block| block.get("jsxInject"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }
}

/// Vite's `json` block: `namedExports` (default true) and `stringify`
/// (`true`, `false`, or Vite's default `"auto"`).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct JsonConfig {
    pub named_exports: Option<bool>,
    pub stringify: Option<serde_json::Value>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HtmlConfig {
    /// `html.cspNonce`: the nonce every injected/served `<script>`, `<style>`
    /// and stylesheet/preload `<link>` carries, plus a `csp-nonce` meta tag.
    pub csp_nonce: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum BoolOrString {
    Bool(bool),
    Str(String),
}

impl From<&str> for BoolOrString {
    fn from(s: &str) -> Self {
        BoolOrString::Str(s.to_string())
    }
}

impl From<String> for BoolOrString {
    fn from(s: String) -> Self {
        BoolOrString::Str(s)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum StringOrList {
    One(String),
    Many(Vec<String>),
}

impl StringOrList {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            StringOrList::One(s) => vec![s.clone()],
            StringOrList::Many(v) => v.clone(),
        }
    }
}

/// Vite's `build.target` / `build.cssTarget`: an engine string or list, or
/// `false` for no lowering at all (build.ts passes rolldown no transform
/// target then). `true` is no target and is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildTarget {
    Off,
    Targets(StringOrList),
}

impl BuildTarget {
    /// The engines named, as written; None for `false`.
    pub fn to_vec(&self) -> Option<Vec<String>> {
        match self {
            BuildTarget::Off => None,
            BuildTarget::Targets(t) => Some(t.to_vec()),
        }
    }
}

impl<'de> Deserialize<'de> for BuildTarget {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::Bool(false) => Ok(BuildTarget::Off),
            serde_json::Value::Bool(true) => Err(serde::de::Error::custom(
                "a build target is an engine string, a list of them, or `false`; `true` names none",
            )),
            other => serde_json::from_value(other)
                .map(BuildTarget::Targets)
                .map_err(serde::de::Error::custom),
        }
    }
}

/// Vite's `experimental` block, the parts a build honors.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExperimentalConfig {
    /// `experimental.renderBuiltUrl` is a function, which the plugin host
    /// keeps: a build asks it for each output file's URL as Vite's
    /// toOutputFilePathInJS and toOutputFilePathWithoutRuntime do (see
    /// `render_built_url_fn`).
    pub render_built_url_fn: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CssConfig {
    pub preprocessor_options: Option<BTreeMap<String, PreprocessorEntry>>,
    /// Vite's `css.devSourcemap`: inline source maps on dev-served CSS.
    pub dev_sourcemap: Option<bool>,
    /// Vite's `css.modules` (postcss-modules options); see `css_modules`.
    pub modules: Option<CssModulesConfig>,
    /// Vite's `css.lightningcss`, as JSON (its build minify spreads it into
    /// lightningcss; see oj_css's `LightningOptions`).
    pub lightningcss: Option<serde_json::Value>,
    /// Vite's `css.transformer`: `"postcss"` (its default) or
    /// `"lightningcss"`, which has its compile pass lower every sheet to the
    /// baseline browsers.
    pub transformer: Option<String>,
}

/// Vite's `css.modules` as it crosses the config boundary: functions arrive
/// as the `"__oj_fn__"` marker, RegExps as `{ "__oj_regex__": source }`.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CssModulesConfig {
    pub locals_convention: Option<serde_json::Value>,
    pub generate_scoped_name: Option<serde_json::Value>,
    pub scope_behaviour: Option<String>,
    pub global_module_paths: Option<Vec<serde_json::Value>>,
    pub export_globals: Option<bool>,
    pub hash_prefix: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PreprocessorEntry {
    pub additional_data: Option<String>,
    /// Every other option, forwarded verbatim: Sass `loadPaths`/`includePaths`,
    /// Less `paths`/`javascriptEnabled`/`globalVars`/`modifyVars`, Stylus
    /// `paths`/`define`, ... (Vite passes preprocessorOptions straight through).
    #[serde(flatten)]
    pub rest: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OptimizeDepsConfig {
    pub no_discovery: Option<bool>,
    /// Vite's `optimizeDeps.holdUntilCrawlEnd` (default true): a cold boot's
    /// first pre-bundle is held until the static-import crawl ends, so deps
    /// the scanner missed join it instead of costing a rerun.
    pub hold_until_crawl_end: Option<bool>,
    pub include: Option<Vec<String>>,
    pub exclude: Option<Vec<String>>,
    pub entries: Option<Vec<String>>,
    /// Deps whose CommonJS exports the scanner can't see statically; forces
    /// CJS->ESM interop for them.
    pub needs_interop: Option<Vec<String>>,
    /// Ignore any cached pre-bundle and rebuild from scratch.
    pub force: Option<bool>,
    /// Opaque options forwarded to the underlying bundler (esbuild on Vite <=7).
    pub esbuild_options: Option<serde_json::Value>,
    /// Opaque options forwarded to the underlying bundler (rolldown on Vite 8).
    pub rolldown_options: Option<serde_json::Value>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PreviewConfig {
    pub port: Option<u16>,
    pub host: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    /// Vite's preview options inherit from `server` when unset (resolvePreviewOptions).
    pub strict_port: Option<bool>,
    /// `true` or a path to open in the browser once the server listens.
    pub open: Option<serde_json::Value>,
    pub cors: Option<CorsConfig>,
    pub allowed_hosts: Option<AllowedHosts>,
    /// Accepted for compatibility; the preview server does not proxy yet (warned about).
    pub proxy: Option<serde_json::Value>,
    /// `preview.https`, falling back to `server.https` like every other field.
    pub https: Option<HttpsConfig>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServerConfig {
    pub port: Option<u16>,
    pub host: Option<String>,
    /// Vite's `server.origin`: what dev asset URLs start with, before the base.
    pub origin: Option<String>,
    pub strict_port: Option<bool>,
    pub open: Option<bool>,
    pub cors: Option<CorsConfig>,
    pub hmr: Option<HmrConfig>,
    pub hmr_gate: Option<bool>,
    /// How long the editor gate holds a change with no flush before it lets
    /// go, in ms (240000 by default).
    pub hmr_gate_max_hold_ms: Option<u64>,
    pub allowed_hosts: Option<AllowedHosts>,
    pub headers: Option<BTreeMap<String, String>>,
    pub proxy: Option<ProxyMap>,
    pub fs: Option<FsConfig>,
    pub warmup: Option<WarmupConfig>,
    pub watch: Option<WatchConfig>,
    /// Vite's `server.forwardConsole`: `bool`, or `{unhandledErrors?, logLevels?}`.
    /// Unset falls back to the OJ_FORWARD_CONSOLE env override, then to
    /// on-under-an-AI-agent-environment, as Vite resolves it.
    pub forward_console: Option<serde_json::Value>,
    /// Vite's `server.https`: node TLS options. Set, the dev server speaks
    /// TLS with ALPN h2 + http/1.1, as Vite serves `http2.createSecureServer`
    /// with `allowHTTP1` whenever https is configured. The extractor
    /// normalizes Buffers and arrays from the resolved config (a plugin like
    /// basic-ssl sets Buffers) into PEM strings; `pfx` and bare `true` carry
    /// no usable certificate and are warned about there.
    pub https: Option<HttpsConfig>,
}

/// A PEM private key and certificate chain (`cert` may hold several
/// concatenated certificates, node's chain form).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HttpsConfig {
    pub key: String,
    pub cert: String,
}

/// Vite's `server.watch`: `ignored` globs (strings; RegExp and function forms
/// cannot cross the config bridge) whose changes never reach HMR or restart.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WatchConfig {
    pub ignored: Option<Vec<String>>,
}

/// Vite's `server.cors`: `true` reflects any origin, `false` disables CORS, an
/// object carries cors-package options; unset means Vite's default (localhost
/// origins only).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum CorsConfig {
    Toggle(bool),
    Options(Box<CorsOptions>),
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CorsOptions {
    /// `true` (any), a string, or a list of exact origins. A RegExp cannot cross
    /// the config boundary; the extractor warns and this falls back to the default.
    pub origin: Option<serde_json::Value>,
    pub methods: Option<serde_json::Value>,
    pub allowed_headers: Option<serde_json::Value>,
    pub credentials: Option<bool>,
    pub max_age: Option<u64>,
}

/// Vite's `server.allowedHosts`: `true` allows any Host header; a list adds
/// hostnames (a leading `.` allows the domain and its subdomains).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AllowedHosts {
    All(bool),
    List(Vec<String>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum HmrConfig {
    Toggle(bool),
    Options(HmrOptions),
}

impl HmrConfig {
    pub fn is_disabled(&self) -> bool {
        matches!(self, HmrConfig::Toggle(false))
    }
}

/// Vite's `server.hmr` object form. `path`, `host`, `protocol`, `clientPort`
/// and `overlay` reach the served client (Vite's clientInjections); `port` is
/// accepted but the socket shares the dev server's port, so only `clientPort`
/// changes what the browser dials.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HmrOptions {
    pub path: Option<String>,
    pub port: Option<u16>,
    pub overlay: Option<bool>,
    pub host: Option<String>,
    pub client_port: Option<u16>,
    pub protocol: Option<String>,
    pub timeout: Option<u64>,
}

/// Vite's `legacy` block: `skipWebSocketTokenCheck` lets a browser page attach
/// to the HMR socket without the per-process `?token=`;
/// `inconsistentCjsInterop` reads a CommonJS dep flagged `__esModule` the way
/// Vite 7 did, whatever the importer's package type.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LegacyConfig {
    pub skip_web_socket_token_check: Option<bool>,
    pub inconsistent_cjs_interop: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WarmupConfig {
    /// Client modules to transform eagerly at startup so their first request is warm.
    pub client_files: Option<Vec<String>>,
    pub ssr_files: Option<Vec<String>>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FsConfig {
    pub allow: Option<Vec<String>>,
    pub strict: Option<bool>,
    pub deny: Option<Vec<String>>,
}

/// `server.proxy` in the order written: Vite takes the first matching context.
pub type ProxyMap = indexmap::IndexMap<String, ProxyEntry>;

// Serialize too: `server.proxy` from an oj config is forwarded to the plugin
// host, which runs the proxy. A function rewrite cannot cross; `{from,to}` can.
// Nearly every entry is the options form; boxing it would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ProxyEntry {
    Target(String),
    Options(ProxyOptions),
}

impl ProxyEntry {
    pub fn target(&self) -> &str {
        match self {
            ProxyEntry::Target(t) => t,
            ProxyEntry::Options(o) => &o.target,
        }
    }
    /// Vite: a string entry is shorthand for `{ target, changeOrigin: true }`.
    pub fn change_origin(&self) -> bool {
        match self {
            ProxyEntry::Target(_) => true,
            ProxyEntry::Options(o) => o.change_origin.unwrap_or(false),
        }
    }
    /// The entry's options, `None` for the string shorthand.
    pub fn options(&self) -> Option<&ProxyOptions> {
        match self {
            ProxyEntry::Options(o) => Some(o),
            ProxyEntry::Target(_) => None,
        }
    }
    /// Whether the entry takes WebSocket upgrades: `ws: true`, or a `ws:` or
    /// `wss:` target, as Vite's upgrade listener reads it.
    pub fn ws(&self) -> bool {
        matches!(self, ProxyEntry::Options(o) if o.ws.unwrap_or(false))
            || self.target().starts_with("ws:")
            || self.target().starts_with("wss:")
    }
    pub fn rewrite_ws_origin(&self) -> bool {
        matches!(self, ProxyEntry::Options(o) if o.rewrite_ws_origin.unwrap_or(false))
    }
    pub fn secure(&self) -> bool {
        match self {
            ProxyEntry::Options(o) => o.secure.unwrap_or(true),
            ProxyEntry::Target(_) => true,
        }
    }
    /// Whether an option of the entry runs on the plugin host alone.
    pub fn needs_plugin_host(&self) -> bool {
        matches!(self, ProxyEntry::Options(o) if o.hosted.as_ref().is_some_and(|h| !h.is_empty()))
    }
    pub fn rewrite(&self) -> Option<(&str, &str)> {
        match self {
            ProxyEntry::Options(o) => o.rewrite.as_ref().map(|r| (r.from.as_str(), r.to.as_str())),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyOptions {
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_origin: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws: Option<bool>,
    /// Verify the target's TLS certificate (http-proxy's `secure`, default true);
    /// `false` accepts a self-signed dev backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
    /// Vite's `rewriteWsOrigin`: on a WebSocket upgrade, replace the browser's
    /// `Origin` with the target's origin (for servers that check it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite_ws_origin: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<ProxyRewrite>,
    /// http-proxy's opt-in redirect and cookie handling (off by default, so a
    /// redirect and its `Set-Cookie` headers reach the browser as written).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_redirects: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_rewrite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_rewrite: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_rewrite: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie_domain_rewrite: Option<CookieRewrite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie_path_rewrite: Option<CookieRewrite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xfwd: Option<bool>,
    /// http-proxy's `headers`: set on every request sent to the target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    /// The options only the plugin host can apply, as the Vite config reader
    /// names them: a `rewrite`, `bypass` or `configure` that is a function,
    /// a `target` that is not a string. The host runs an entry that has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosted: Option<Vec<String>>,
}

/// http-proxy's `cookieDomainRewrite` / `cookiePathRewrite`: `false` (off), a
/// string (every value becomes it), or a map from old value to new, `"*"`
/// matching any; an empty new value removes the attribute.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum CookieRewrite {
    Off(bool),
    All(String),
    Map(std::collections::BTreeMap<String, String>),
}

impl CookieRewrite {
    /// The map form http-proxy reads (`{ "*": s }` for a string), `None` off.
    pub fn config(&self) -> Option<std::collections::BTreeMap<String, String>> {
        match self {
            CookieRewrite::Off(_) => None,
            CookieRewrite::All(s) => Some([("*".to_string(), s.clone())].into()),
            CookieRewrite::Map(m) => Some(m.clone()),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProxyRewrite {
    pub from: String,
    pub to: String,
}

/// `resolve.alias` in the order it was written. Vite tries the entries in
/// order and takes the first match (normalizeAlias keeps an object's key
/// order), so `{ "@/lib/client": ..., "@": ... }` sends `@/lib/client` to its
/// own entry, never through `@`. An object or Vite's `[{ find, replacement }]`
/// array.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AliasList(pub Vec<(String, String)>);

impl AliasList {
    pub fn get(&self, find: &str) -> Option<&String> {
        self.0.iter().find(|(f, _)| f == find).map(|(_, r)| r)
    }

    /// Adds `find` at the end unless an entry has it already.
    pub fn insert_if_absent(&mut self, find: String, replacement: String) {
        if self.get(&find).is_none() {
            self.0.push((find, replacement));
        }
    }

    /// Adds an entry as written in a config, after Vite's
    /// normalizeSingleAlias: a find and replacement that both end in `/`
    /// lose it (`{ "@/": "/src/" }` is `{ "@": "/src" }`).
    fn push_written(&mut self, find: String, replacement: String) {
        match (find.strip_suffix('/'), replacement.strip_suffix('/')) {
            (Some(f), Some(r)) => self.insert_if_absent(f.to_string(), r.to_string()),
            _ => self.insert_if_absent(find, replacement),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, String)> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<'de> Deserialize<'de> for AliasList {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = AliasList;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an alias object or an array of { find, replacement }")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<AliasList, A::Error> {
                let mut list = AliasList::default();
                while let Some((find, replacement)) = map.next_entry::<String, String>()? {
                    list.push_written(find, replacement);
                }
                Ok(list)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<AliasList, A::Error> {
                #[derive(Deserialize)]
                struct Entry {
                    find: String,
                    replacement: String,
                }
                let mut list = AliasList::default();
                while let Some(Entry { find, replacement }) = seq.next_element::<Entry>()? {
                    list.push_written(find, replacement);
                }
                Ok(list)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ResolveConfig {
    pub alias: Option<AliasList>,
    pub dedupe: Option<Vec<String>>,
    pub extensions: Option<Vec<String>>,
    pub main_fields: Option<Vec<String>>,
    pub conditions: Option<Vec<String>>,
    /// Vite's `resolve.externalConditions`: what externalized SSR deps resolve
    /// with instead of the environment's conditions.
    pub external_conditions: Option<Vec<String>>,
    pub preserve_symlinks: Option<bool>,
    /// Vite 8's `resolve.tsconfigPaths`: its own resolver applies tsconfig
    /// `paths`.
    pub tsconfig_paths: Option<bool>,
    /// Whether vite-tsconfig-paths is among the resolved plugins, as the
    /// plugin host reports it (None when no host ran).
    #[serde(skip)]
    pub tsconfig_paths_plugin: Option<bool>,
    /// Whether vite-tsconfig-paths is listed with no plugin host to run it
    /// (the Rust reader's plain Start config): oj stands in for the plugin.
    #[serde(skip)]
    pub tsconfig_paths_stand_in: Option<bool>,
    /// vite-tsconfig-paths' `projects` option as the config lists it, each
    /// relative to the root (the Rust reader's; None for the plugin's
    /// discovery).
    #[serde(skip)]
    pub tsconfig_paths_projects: Option<Vec<String>>,
    /// Vite's top-level `tsconfig` option, resolved: the one file its own
    /// resolver reads.
    #[serde(skip)]
    pub tsconfig_file: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BuildConfig {
    pub out_dir: Option<String>,
    /// `build.target`: an esbuild/oxc target string or array, Vite's
    /// `"baseline-widely-available"` / `"modules"` names, or `false` for no
    /// lowering (see `build_targets_opt`).
    pub target: Option<BuildTarget>,
    /// `true`/`false`, or a minifier name (`"oxc"`, `"esbuild"`, `"terser"`),
    /// which all mean "minify" (oj minifies with oxc).
    pub minify: Option<BoolOrString>,
    /// Vite's `build.cssTarget`: browser targets for CSS lowering, or `false`;
    /// defaults to `build.target` (see `build_css_targets_opt`).
    pub css_target: Option<BuildTarget>,
    /// Vite's `build.cssMinify`: `true`/`false` or a minifier name (all mean
    /// "minify"); defaults to `build.minify` (see `build_css_minify`).
    pub css_minify: Option<BoolOrString>,
    /// `true`/`false`, or `"inline"` / `"hidden"` (see `build_sourcemap`).
    pub sourcemap: Option<BoolOrString>,
    /// Vite's `build.emptyOutDir`: unset means "empty when outDir is inside root".
    pub empty_out_dir: Option<bool>,
    /// Accepted for compatibility; oj minifies with oxc, so this is ignored.
    pub terser_options: Option<serde_json::Value>,
    /// Vite's `build.modulePreload`: `false`, or `{ polyfill: bool }` (the
    /// `resolveDependencies` function cannot be carried; it is ignored).
    pub module_preload: Option<serde_json::Value>,
    pub lib: Option<LibConfig>,
    /// SSR entry: a path, or `true` to use `rollupOptions.input` (Vite).
    pub ssr: Option<BoolOrString>,
    /// Vite's `build.ssrManifest`: `true` for `.vite/ssr-manifest.json`, or a file name.
    pub ssr_manifest: Option<BoolOrString>,
    pub prerender: Option<Vec<String>>,
    pub rollup_options: Option<serde_json::Value>,
    pub rolldown_options: Option<serde_json::Value>,
    pub assets_inline_limit: Option<u64>,
    /// `build.assetsInlineLimit` is a function, which the plugin host keeps:
    /// dev asks it per file (Vite's shouldInline).
    pub assets_inline_limit_fn: Option<bool>,
    /// Each environment's own `build.assetsInlineLimit` (`{ name: n | "fn" }`).
    pub assets_inline_limit_envs: Option<serde_json::Value>,
    pub css_code_split: Option<bool>,
    pub copy_public_dir: Option<bool>,
    /// Vite's `build.emitAssets`: whether a server environment's build writes
    /// its assets (the client's always does). See `ssr_emit_assets`.
    pub emit_assets: Option<bool>,
    /// Vite's `build.ssrEmitAssets`: the ssr environment's `emitAssets`,
    /// over the environment's own declaration. See `ssr_emit_assets`.
    pub ssr_emit_assets: Option<bool>,
    /// Vite's `build.assetsDir` (default `assets`): where hashed chunks and
    /// assets go under outDir.
    pub assets_dir: Option<String>,
    /// Vite's `build.manifest`: `true` for `.vite/manifest.json`, or a file name.
    pub manifest: Option<BoolOrString>,
    /// Vite's `build.reportCompressedSize` (default true): gzip column in the report.
    pub report_compressed_size: Option<bool>,
    /// Vite's `build.chunkSizeWarningLimit` in kB (default 500).
    pub chunk_size_warning_limit: Option<f64>,
    /// Vite's `build.write`; only `true` is supported (oj writes the bundle to disk).
    pub write: Option<bool>,
    /// Vite's `build.watch`; not supported by oj (warned about, ignored).
    pub watch: Option<serde_json::Value>,
    /// Vite's `build.license`; not supported by oj (warned about, ignored).
    pub license: Option<serde_json::Value>,
    /// Vite's `build.commonjsOptions`; rolldown handles CJS natively (warned about, ignored).
    pub commonjs_options: Option<serde_json::Value>,
}

/// Vite's `build.lib.entry`: one path, a list (each named by its file stem), or
/// `{ alias: path }`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum LibEntry {
    One(String),
    Many(Vec<String>),
    Named(std::collections::BTreeMap<String, String>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibConfig {
    pub entry: LibEntry,
    pub name: Option<String>,
    pub formats: Option<Vec<String>>,
    /// Output name without extension (Vite: defaults to the package.json name
    /// for a single entry, else each entry's own name).
    pub file_name: Option<String>,
    /// Name of the emitted stylesheet without extension (Vite `build.lib.cssFileName`).
    pub css_file_name: Option<String>,
}

#[cfg(test)]
mod proxy_entry_tests {
    use super::*;

    /// `hosted` names the options only the plugin host applies; an empty list,
    /// none, or a string entry needs no host. `headers` and `hosted` round-trip.
    #[test]
    fn hosted_options_need_the_plugin_host() {
        let entry = |json: &str| serde_json::from_str::<ProxyEntry>(json).unwrap();
        assert!(!entry(r#""http://a.test""#).needs_plugin_host());
        assert!(!entry(r#"{"target":"http://a.test","changeOrigin":true}"#).needs_plugin_host());
        assert!(!entry(r#"{"target":"http://a.test","hosted":[]}"#).needs_plugin_host());
        let hosted = entry(r#"{"target":"","hosted":["target"],"headers":{"x-k":"1"}}"#);
        assert!(hosted.needs_plugin_host());
        let json = serde_json::to_value(&hosted).unwrap();
        assert_eq!(json["hosted"], serde_json::json!(["target"]));
        assert_eq!(json["headers"]["x-k"], "1");
        assert!(
            json.get("rewrite").is_none(),
            "unset options are left out: {json}"
        );
    }

    /// Vite proxies an upgrade for `ws: true`, or for a `ws:`/`wss:` target.
    #[test]
    fn ws_entries_follow_vite() {
        let entry = |json: &str| serde_json::from_str::<ProxyEntry>(json).unwrap();
        assert!(entry(r#"{"target":"http://a.test","ws":true}"#).ws());
        assert!(entry(r#"{"target":"wss://a.test"}"#).ws());
        assert!(entry(r#""ws://a.test""#).ws());
        assert!(!entry(r#"{"target":"http://a.test"}"#).ws());
        assert!(!entry(r#"{"target":"http://a.test","ws":false}"#).ws());
    }

    /// The map keeps the order written: the first matching context wins.
    #[test]
    fn proxy_keeps_the_order_written() {
        let cfg: OjConfig = serde_json::from_str(
            r#"{"server":{"proxy":{"/z":"http://z.test","/api/v2":"http://v2.test","/api":"http://a.test"}}}"#,
        )
        .unwrap();
        let proxy = cfg.server.unwrap().proxy.unwrap();
        assert_eq!(proxy.keys().collect::<Vec<_>>(), ["/z", "/api/v2", "/api"]);
        let again: OjConfig = serde_json::from_str(
            &serde_json::to_string(&serde_json::json!({"server": {"proxy": proxy}})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            again
                .server
                .unwrap()
                .proxy
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["/z", "/api/v2", "/api"]
        );
    }
}

#[cfg(test)]
mod worker_options_tests {
    use super::*;

    /// Vite's worker plugin reads `config.worker.rolldownOptions`, the
    /// resolved config aliasing the older `rollupOptions`; a non-object
    /// (or nothing) is none.
    #[test]
    fn worker_rolldown_options_take_either_name() {
        let cfg = |json: &str| serde_json::from_str::<OjConfig>(json).unwrap();
        let rolldown = cfg(
            r#"{"worker":{"format":"es","rolldownOptions":{"output":{"entryFileNames":"w/[name].js"}}}}"#,
        );
        assert_eq!(
            worker_rolldown_options(&rolldown).and_then(|v| v["output"]["entryFileNames"].as_str()),
            Some("w/[name].js")
        );
        let rollup = cfg(r#"{"worker":{"rollupOptions":{"external":["fs"]}}}"#);
        assert_eq!(
            worker_rolldown_options(&rollup).and_then(|v| v["external"][0].as_str()),
            Some("fs")
        );
        assert!(worker_rolldown_options(&cfg(r#"{"worker":{"format":"iife"}}"#)).is_none());
        assert!(worker_rolldown_options(&cfg(r#"{"worker":{"rolldownOptions":1}}"#)).is_none());
        assert!(worker_rolldown_options(&cfg("{}")).is_none());
    }
}
