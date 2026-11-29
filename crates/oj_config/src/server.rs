use crate::schema::*;
use std::path::{Path, PathBuf};

/// `define` entries as `(key, replacement)`: strings verbatim, anything else
/// as its JSON text.
fn defines_of<'a>(
    entries: impl Iterator<Item = (&'a String, &'a serde_json::Value)>,
) -> Vec<(String, String)> {
    entries
        .map(|(k, v)| {
            let value = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (k.clone(), value)
        })
        .collect()
}

/// `html.cspNonce`, when set and non-empty.
pub fn html_csp_nonce(config: &OjConfig) -> Option<String> {
    config
        .html
        .as_ref()
        .and_then(|h| h.csp_nonce.clone())
        .filter(|n| !n.is_empty())
}

/// The public directory, absolute: Vite's `publicDir` (default `<root>/public`),
/// or None when the config sets `publicDir: false`.
pub fn public_dir(config: &OjConfig, root: &Path) -> Option<PathBuf> {
    match config.public_dir.as_ref() {
        Some(BoolOrString::Bool(false)) => None,
        Some(BoolOrString::Str(s)) if !s.is_empty() => Some(root.join(s)),
        _ => Some(root.join("public")),
    }
}

/// Vite's `cacheDir`, absolute (resolveConfig in config.ts): the config's
/// value resolved against the root; else `node_modules/.vite` under the
/// nearest directory at or above the root holding a package.json (Vite's
/// findNearestPackageData, so a root inside a package caches above itself;
/// a package.json Vite cannot load is passed over for the next one up);
/// else, with no manifest anywhere, under the root's node_modules when it
/// has one and `<root>/.vite` otherwise. An empty string is unset, as Vite's
/// `if (config.cacheDir)` reads it.
pub fn cache_dir(config: &OjConfig, root: &Path) -> PathBuf {
    if let Some(dir) = config.cache_dir.as_deref().filter(|d| !d.is_empty()) {
        return root.join(dir);
    }
    match nearest_package_dir(root) {
        Some(pkg) => pkg.join("node_modules/.vite"),
        None if root.join("node_modules").is_dir() => root.join("node_modules/.vite"),
        None => root.join(".vite"),
    }
}

/// The directory Vite's `findNearestPackageData` answers with for `dir`: the
/// nearest at or above it whose package.json Vite can load.
pub fn nearest_package_dir(dir: &Path) -> Option<&Path> {
    dir.ancestors()
        .find(|d| manifest_loads(&d.join("package.json")))
}

/// The `type` field of the package.json Vite's `findNearestPackageData(root)`
/// answers with: the nearest at or above `root` that loads (an `app/` without
/// a manifest under a `"type": "module"` package is `module`). None when no
/// manifest is found or the nearest one has no `type`. The SSR output's
/// extension follows it (build.ts: `.mjs`/`.cjs` against the package type).
pub fn nearest_package_type(root: &Path) -> Option<String> {
    let dir = nearest_package_dir(root)?;
    manifest_type(&dir.join("package.json")).flatten()
}

/// Whether Vite's `loadPackageData` returns for this package.json.
fn manifest_loads(path: &Path) -> bool {
    manifest_type(path).is_some()
}

/// The `type` of the package.json at `path` as Vite's `loadPackageData`
/// reads it, or None when it throws there. `findNearestPackageData` catches
/// that throw and walks on to the parent directory, so a file that is empty,
/// is not JSON or holds `null` is no manifest to it. Read as Vite reads it:
/// bytes decoded leniently, a leading BOM dropped, any JSON value but `null`
/// accepted (`const { sideEffects } = data` throws for `null` alone), and a
/// `sideEffects` array whose member has no `includes` (anything but a string
/// or an array) throwing too.
pub fn manifest_type(path: &Path) -> Option<Option<String>> {
    if !path.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    // The grammar alone, as `JSON.parse` holds it: no limit on nesting, on a
    // number's size or on what a `\u` escape names.
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Null) => None,
        Ok(data) => {
            let loads = match data.get("sideEffects") {
                Some(serde_json::Value::Array(members)) => {
                    members.iter().all(|m| m.is_string() || m.is_array())
                }
                _ => true,
            };
            loads.then(|| {
                data.get("type")
                    .and_then(|kind| kind.as_str())
                    .map(str::to_string)
            })
        }
        // JSON a `Value` cannot hold (a lone surrogate escape, 1e999, nesting
        // past serde's limit), which `JSON.parse` takes. Its `sideEffects`
        // and `type` are not looked at.
        Err(_) => Some(None),
    }
}

/// `server.strictPort` (Vite default false: try the next free port).
pub fn server_strict_port(config: &OjConfig) -> bool {
    config
        .server
        .as_ref()
        .and_then(|s| s.strict_port)
        .unwrap_or(false)
}

/// `envDir`: the directory Vite's loadEnv reads the mode's `.env` files
/// from, relative to the root (default the root itself); `None` for
/// `envDir: false`, which reads no env file at all (env.ts
/// getEnvFilesForMode). The deprecated `envFile: false` means `envDir:
/// false` (config.ts: `envDir = config.envFile === false ? false : ...`).
pub fn env_dir(config: &OjConfig, root: &Path) -> Option<PathBuf> {
    if config.env_file == Some(false) {
        return None;
    }
    match config.env_dir.as_ref() {
        Some(BoolOrString::Bool(false)) => None,
        Some(BoolOrString::Str(dir)) => Some(root.join(dir)),
        Some(BoolOrString::Bool(true)) | None => Some(root.to_path_buf()),
    }
}

/// Vite's `resolveEnvPrefix` (env.ts): `envPrefix` as a list, unset meaning
/// `VITE_` (an empty list exposes nothing: the default is only a default),
/// refusing a list with an empty prefix in it, which would expose every
/// variable of the process to client code. Vite's resolveConfig throws on
/// it, so a build or dev server never starts; an extraction of such a
/// config fails the same way and hands oj the raw `envPrefix`, so oj
/// refuses it here.
pub fn resolve_env_prefix(config: &OjConfig) -> Result<Vec<String>, String> {
    let prefixes = written_env_prefixes(config);
    if prefixes.iter().any(|p| p.is_empty()) {
        return Err(
            "envPrefix option contains value '', which could lead unexpected exposure of sensitive information."
                .to_string(),
        );
    }
    if prefixes.iter().any(|p| p.chars().any(char::is_whitespace)) {
        eprintln!(
            "[vite] Warning: envPrefix option contains values with whitespace, which does not work in practice."
        );
    }
    Ok(prefixes)
}

/// [`resolve_env_prefix`] for a reader that cannot fail: an empty prefix is
/// left out instead of matching every variable (a list of only empty ones
/// exposes nothing). The server and build entry points reject the config
/// through `resolve_env_prefix` first.
pub fn env_prefixes(config: &OjConfig) -> Vec<String> {
    written_env_prefixes(config)
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect()
}

/// `envPrefix` as written, a string as a list of one; unset means Vite's
/// `VITE_` (env.ts: the default applies to `undefined` alone, so `[]` is
/// an empty list).
fn written_env_prefixes(config: &OjConfig) -> Vec<String> {
    config
        .env_prefix
        .as_ref()
        .map_or_else(|| vec!["VITE_".to_string()], StringOrList::to_vec)
}

/// `server.fs.deny` as written (Vite's defaults are applied by the caller).
pub fn server_fs_deny(config: &OjConfig) -> Vec<String> {
    config
        .server
        .as_ref()
        .and_then(|s| s.fs.as_ref())
        .and_then(|f| f.deny.as_ref())
        .cloned()
        .unwrap_or_default()
}

/// Top-level `define`.
pub fn config_defines(config: &OjConfig) -> Vec<(String, String)> {
    config
        .define
        .as_ref()
        .map(|d| defines_of(d.iter()))
        .unwrap_or_default()
}

/// `server.warmup.clientFiles` / `server.warmup.ssrFiles`: modules compiled
/// eagerly at startup.
pub fn server_warmup_files(config: &OjConfig) -> (Vec<String>, Vec<String>) {
    let w = config.server.as_ref().and_then(|s| s.warmup.as_ref());
    let take = |f: Option<&Vec<String>>| f.cloned().unwrap_or_default();
    (
        take(w.and_then(|w| w.client_files.as_ref())),
        take(w.and_then(|w| w.ssr_files.as_ref())),
    )
}

/// `environments.<env_name>.define`.
pub fn environment_defines(config: &OjConfig, env_name: &str) -> Vec<(String, String)> {
    config
        .environments
        .as_ref()
        .and_then(|envs| envs.get(env_name))
        .and_then(|env| env.get("define"))
        .and_then(|d| d.as_object())
        .map(|d| defines_of(d.iter()))
        .unwrap_or_default()
}

#[cfg(test)]
mod proxy_secure_tests {
    use super::*;

    #[test]
    fn proxy_secure_defaults_on_and_reads_false() {
        let cfg: OjConfig = serde_json::from_str(
            r#"{"server":{"proxy":{
            "/a": "https://a.test",
            "/b": { "target": "https://b.test", "ws": true },
            "/c": { "target": "https://c.test", "secure": false }
        }}}"#,
        )
        .unwrap();
        let proxy = cfg.server.unwrap().proxy.unwrap();
        assert!(proxy["/a"].secure());
        assert!(proxy["/b"].secure());
        assert!(!proxy["/c"].secure());
    }
}

#[cfg(test)]
mod public_dir_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    use crate::build::{build_css_minify, build_css_targets, build_targets};
    use crate::css::{css_modules, CssModulesSettings};

    #[test]
    fn css_target_and_minify_default_to_the_js_settings() {
        let none: OjConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(build_css_targets(&none), build_targets(&none));
        assert!(build_css_minify(&none, false));
        let js_off: OjConfig = serde_json::from_str(r#"{"build":{"minify":false}}"#).unwrap();
        assert!(
            !build_css_minify(&js_off, false),
            "cssMinify follows build.minify"
        );
        assert!(
            build_css_minify(&js_off, true),
            "server builds minify CSS by default"
        );
        let explicit: OjConfig =
            serde_json::from_str(r#"{"build":{"minify":false,"cssMinify":"lightningcss","cssTarget":["chrome120","modules"]}}"#).unwrap();
        assert!(build_css_minify(&explicit, false));
        let t = build_css_targets(&explicit);
        assert_eq!(t[0], "chrome120");
        assert!(
            t.contains(&"safari14".to_string()),
            "modules preset expands: {t:?}"
        );
        let off: OjConfig = serde_json::from_str(r#"{"build":{"cssMinify":false}}"#).unwrap();
        assert!(!build_css_minify(&off, false));
    }

    #[test]
    fn css_modules_settings_read_strings_and_regex_markers() {
        let cfg: OjConfig = serde_json::from_str(
            r#"{"css":{"modules":{
                "localsConvention":"camelCaseOnly",
                "generateScopedName":"__oj_fn__",
                "scopeBehaviour":"global",
                "globalModulePaths":[{"__oj_regex__":"global\\.css$"},"legacy",{"__oj_regex__":"\\.Global\\.css$","flags":"i"}],
                "getJSON":"__oj_fn__"
            }}}"#,
        )
        .unwrap();
        let m = css_modules(&cfg);
        assert_eq!(m.locals_convention.as_deref(), Some("camelCaseOnly"));
        assert_eq!(m.generate_scoped_name, None, "function form is dropped");
        assert!(m.global_scope);
        assert_eq!(
            m.global_module_paths,
            vec![
                "global\\.css$".to_string(),
                "legacy".to_string(),
                "(?i)\\.Global\\.css$".to_string()
            ],
            "a RegExp's `i` flag is kept inline for the regex crate"
        );
        assert_eq!(
            css_modules(&serde_json::from_str("{}").unwrap()),
            CssModulesSettings::default()
        );
    }

    #[test]
    fn public_dir_reads_path_default_and_false() {
        let root = Path::new("/app");
        let none: OjConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(public_dir(&none, root), Some(PathBuf::from("/app/public")));
        let custom: OjConfig = serde_json::from_str(r#"{"publicDir":"static"}"#).unwrap();
        assert_eq!(
            public_dir(&custom, root),
            Some(PathBuf::from("/app/static"))
        );
        let off: OjConfig = serde_json::from_str(r#"{"publicDir":false}"#).unwrap();
        assert_eq!(public_dir(&off, root), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_file_false_is_env_dir_false() {
        let root = Path::new("/app");
        let off: OjConfig = serde_json::from_str(r#"{"envFile":false}"#).unwrap();
        assert_eq!(
            env_dir(&off, root),
            None,
            "the deprecated alias reads no env file"
        );
        let dir: OjConfig = serde_json::from_str(r#"{"envFile":false,"envDir":"env"}"#).unwrap();
        assert_eq!(
            env_dir(&dir, root),
            None,
            "envFile: false wins over a directory"
        );
        let on: OjConfig = serde_json::from_str(r#"{"envDir":"env"}"#).unwrap();
        assert_eq!(env_dir(&on, root), Some(root.join("env")));
        assert_eq!(
            env_dir(&OjConfig::default(), root),
            Some(root.to_path_buf())
        );
    }

    #[test]
    fn env_prefix_accepts_string_or_array_and_defaults() {
        // A single string stays a one-element list (back-compat).
        let one: OjConfig = serde_json::from_str(r#"{"envPrefix":"PUBLIC_"}"#).unwrap();
        assert_eq!(env_prefixes(&one), vec!["PUBLIC_".to_string()]);
        // An array exposes every listed prefix.
        let many: OjConfig = serde_json::from_str(r#"{"envPrefix":["VITE_","PUBLIC_"]}"#).unwrap();
        assert_eq!(
            env_prefixes(&many),
            vec!["VITE_".to_string(), "PUBLIC_".to_string()]
        );
        // Absent (or empty) falls back to Vite's default VITE_.
        let none: OjConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(env_prefixes(&none), vec!["VITE_".to_string()]);
        // Vite's default applies to an unset option alone: `[]` exposes
        // nothing (resolveEnvPrefix's `envPrefix = 'VITE_'` parameter default).
        let empty: OjConfig = serde_json::from_str(r#"{"envPrefix":[]}"#).unwrap();
        assert_eq!(env_prefixes(&empty), Vec::<String>::new());
        assert_eq!(resolve_env_prefix(&empty).unwrap(), Vec::<String>::new());
    }

    // Vite's resolveEnvPrefix throws on an empty prefix: `"".startsWith`
    // matches every key, so `envPrefix: ""` would bake the whole process
    // environment into the client bundle.
    #[test]
    fn an_empty_env_prefix_is_refused_as_vite_refuses_it() {
        for json in [
            r#"{"envPrefix":""}"#,
            r#"{"envPrefix":["VITE_",""]}"#,
            r#"{"envPrefix":[""]}"#,
        ] {
            let cfg: OjConfig = serde_json::from_str(json).unwrap();
            let err = resolve_env_prefix(&cfg).unwrap_err();
            assert!(
                err.starts_with("envPrefix option contains value ''"),
                "{json}: {err}"
            );
            // The lenient reader never answers with the empty prefix.
            assert!(
                env_prefixes(&cfg).iter().all(|p| !p.is_empty()),
                "{json}: {:?}",
                env_prefixes(&cfg)
            );
        }
        let only_empty: OjConfig = serde_json::from_str(r#"{"envPrefix":[""]}"#).unwrap();
        assert_eq!(
            env_prefixes(&only_empty),
            Vec::<String>::new(),
            "the lenient reader exposes nothing, never everything"
        );
        let mixed: OjConfig = serde_json::from_str(r#"{"envPrefix":["VITE_",""]}"#).unwrap();
        assert_eq!(env_prefixes(&mixed), vec!["VITE_".to_string()]);
        let fine: OjConfig = serde_json::from_str(r#"{"envPrefix":["VITE_","PUBLIC_"]}"#).unwrap();
        assert_eq!(
            resolve_env_prefix(&fine).unwrap(),
            vec!["VITE_".to_string(), "PUBLIC_".to_string()]
        );
        let none: OjConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(
            resolve_env_prefix(&none).unwrap(),
            vec!["VITE_".to_string()]
        );
    }

    // Vite's define plugin writes a key defined `undefined` as the text
    // `undefined` (handleDefineValue); extraction hands it over as that
    // text, and a string define is its replacement verbatim.
    #[test]
    fn an_undefined_define_is_the_text_undefined() {
        let cfg: OjConfig = serde_json::from_str(
            r#"{"define":{"__X__":"undefined","__N__":null,"__S__":"\"s\"","__O__":{"a":1}},
                "environments":{"client":{"define":{"__E__":"undefined"}}}}"#,
        )
        .unwrap();
        let defines = config_defines(&cfg);
        let of = |k: &str| {
            defines
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(of("__X__"), Some("undefined"));
        assert_eq!(of("__N__"), Some("null"), "a null define is JSON null");
        assert_eq!(of("__S__"), Some("\"s\""));
        assert_eq!(of("__O__"), Some("{\"a\":1}"));
        assert_eq!(
            environment_defines(&cfg, "client"),
            vec![("__E__".to_string(), "undefined".to_string())]
        );
    }

    #[test]
    fn server_fs_deny_accessor() {
        let json = r#"{"server":{"fs":{"deny":["secrets/**","*.key"]}}}"#;
        let cfg: OjConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            server_fs_deny(&cfg),
            vec!["secrets/**".to_string(), "*.key".to_string()]
        );
        // Absent server / fs / deny is an empty list (defaults applied elsewhere).
        let empty: OjConfig = serde_json::from_str("{}").unwrap();
        assert!(server_fs_deny(&empty).is_empty());
    }

    #[test]
    fn server_strict_port_accessor_defaults_false() {
        let on: OjConfig = serde_json::from_str(r#"{"server":{"strictPort":true}}"#).unwrap();
        assert!(server_strict_port(&on));
        // Vite's default is false (auto-increment) when unset.
        let off: OjConfig = serde_json::from_str(r#"{"server":{"port":3000}}"#).unwrap();
        assert!(!server_strict_port(&off));
        let empty: OjConfig = serde_json::from_str("{}").unwrap();
        assert!(!server_strict_port(&empty));
    }
}

#[cfg(test)]
mod cache_dir_tests {
    use super::*;

    fn config(json: &str) -> OjConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn the_configs_cache_dir_resolves_against_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        assert_eq!(
            cache_dir(&config(r#"{"cacheDir":".cache/vite"}"#), &root),
            root.join(".cache/vite")
        );
        assert_eq!(
            cache_dir(&config(r#"{"cacheDir":"/abs/cache"}"#), &root),
            PathBuf::from("/abs/cache")
        );
        assert_eq!(
            cache_dir(&config(r#"{"cacheDir":""}"#), &root),
            root.join("node_modules/.vite"),
            "empty is unset"
        );
    }

    #[test]
    fn the_default_sits_under_the_nearest_package_json() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pkg/app");
        std::fs::create_dir_all(&root).unwrap();
        let none = config("{}");
        assert_eq!(
            cache_dir(&none, &root),
            root.join(".vite"),
            "no manifest, no node_modules"
        );
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        assert_eq!(
            cache_dir(&none, &root),
            root.join("node_modules/.vite"),
            "no manifest, a node_modules dir in the root"
        );
        std::fs::write(dir.path().join("pkg/package.json"), "{}").unwrap();
        assert_eq!(
            cache_dir(&none, &root),
            dir.path().join("pkg/node_modules/.vite"),
            "the manifest above the root wins over the root's node_modules"
        );
        std::fs::write(root.join("package.json"), "{}").unwrap();
        assert_eq!(
            cache_dir(&none, &root),
            root.join("node_modules/.vite"),
            "the root's own manifest is the nearest"
        );
    }

    /// Vite's findNearestPackageData catches what loadPackageData throws and
    /// goes on to the parent directory.
    #[test]
    fn a_package_json_vite_cannot_load_is_passed_over() {
        let none = config("{}");
        let above = |manifest: &[u8]| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("ws/app");
            std::fs::create_dir_all(root.join("node_modules")).unwrap();
            std::fs::write(dir.path().join("ws/package.json"), r#"{"name":"ws"}"#).unwrap();
            std::fs::write(root.join("package.json"), manifest).unwrap();
            let got = cache_dir(&none, &root);
            if got == dir.path().join("ws/node_modules/.vite") {
                true
            } else {
                assert_eq!(got, root.join("node_modules/.vite"));
                false
            }
        };
        let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
        for unloadable in [
            &b""[..],
            b"   \n",
            b"{",
            b"{\"name\": \"app\",}",
            b"null",
            b"// a comment\n{}",
            br#"{"sideEffects":[1]}"#,
            br#"{"sideEffects":[null]}"#,
            br#"{"sideEffects":[{}]}"#,
            br#"{"sideEffects":[true]}"#,
            b"\xef\xbb\xbf\xef\xbb\xbf{}",
            b"{\"a\":1}\xe9",
            b"[[[",
        ] {
            assert!(
                above(unloadable),
                "{:?} is no manifest to Vite",
                String::from_utf8_lossy(unloadable)
            );
        }
        for loadable in [
            &b"{}"[..],
            b"\xef\xbb\xbf{}",
            b"[]",
            b"1",
            b"\"text\"",
            b"true",
            b"{\"name\": \"caf\xe9\"}",
            br#"{"sideEffects":false}"#,
            br#"{"sideEffects":[]}"#,
            br#"{"sideEffects":["*.css",["a"]]}"#,
            br#"{"sideEffects":"x"}"#,
            br#"{"sideEffects":null}"#,
            br#"{"sideEffects":[[1]]}"#,
            // JSON.parse takes these; serde's Value does not.
            br#"{"name":"\ud800"}"#,
            br#"{"big":1e999}"#,
            deep.as_bytes(),
        ] {
            assert!(
                !above(loadable),
                "{:?} is a manifest to Vite",
                String::from_utf8_lossy(loadable)
            );
        }
    }

    #[test]
    fn a_package_json_that_is_a_directory_or_unloadable_all_the_way_up_is_no_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir_all(root.join("package.json")).unwrap();
        // Nothing above a temp dir is expected to hold a package.json.
        if dir
            .path()
            .ancestors()
            .any(|d| d.join("package.json").exists())
        {
            return;
        }
        let none = config("{}");
        assert_eq!(cache_dir(&none, &root), root.join(".vite"));
        std::fs::remove_dir(root.join("package.json")).unwrap();
        std::fs::write(root.join("package.json"), "").unwrap();
        assert_eq!(cache_dir(&none, &root), root.join(".vite"));
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        assert_eq!(cache_dir(&none, &root), root.join("node_modules/.vite"));
    }
}

#[cfg(test)]
mod nearest_package_type_tests {
    use super::*;

    /// Vite's `findNearestPackageData(root)` walks up from the root: an `app/`
    /// without a manifest under a `"type": "module"` package is `module`.
    #[test]
    fn walks_up_to_the_nearest_manifests_type() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        let app = pkg.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(pkg.join("package.json"), r#"{ "type": "module" }"#).unwrap();
        assert_eq!(nearest_package_type(&app).as_deref(), Some("module"));
        assert_eq!(nearest_package_type(&pkg).as_deref(), Some("module"));

        // The app's own manifest answers first, with or without a type.
        std::fs::write(app.join("package.json"), r#"{ "name": "app" }"#).unwrap();
        assert_eq!(nearest_package_type(&app), None, "the nearest has no type");
        std::fs::write(app.join("package.json"), r#"{ "type": "commonjs" }"#).unwrap();
        assert_eq!(nearest_package_type(&app).as_deref(), Some("commonjs"));

        // A manifest Vite's loadPackageData throws on is walked past.
        std::fs::write(app.join("package.json"), "not json").unwrap();
        assert_eq!(nearest_package_type(&app).as_deref(), Some("module"));
    }
}
