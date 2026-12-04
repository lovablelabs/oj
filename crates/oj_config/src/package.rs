// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! oj's own `package` section: the build of a published npm package, written
//! in tsdown's words with tsdown's defaults, so a `tsdown.config.ts` ports
//! key for key. It sits beside Vite's `build.lib` (which stays Vite's) and
//! resolves to the library build's own config plus what tsdown decides
//! differently from Vite: the entries' names, the dependency rule, the
//! platform, the file extensions and the copy list.
//!
//! The defaults are tsdown 0.22's (`src/config/options.ts`): `src/index.ts`,
//! `esm`, `dist`, platform `node`, no minify, no lowering unless
//! `engines.node` names a floor, dependencies and peers external, a hash in
//! chunk names, `clean`.

use crate::schema::*;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// One resolved package build: the config the library build reads and the
/// tsdown decisions it takes on top.
#[derive(Debug, Clone)]
pub struct PackageBuild {
    /// `name`: the label the report prints for a package that builds twice.
    pub label: Option<String>,
    /// The package root the config was read from; `copy` paths resolve
    /// against it.
    pub root: PathBuf,
    /// The library build's config: `build.lib` with the named entries and
    /// the normalized formats, `build.outDir`, `build.minify`, `build.target`,
    /// `build.sourcemap`, `build.emptyOutDir` (tsdown's `clean`), `define`,
    /// no public directory, no `package` of its own.
    pub config: OjConfig,
    pub platform: PackagePlatform,
    pub externals: PackageExternals,
    /// `copy`, one entry per `from`, as written: the build resolves them
    /// against the root and the outDir it writes to (`--outDir` included).
    pub copy: Vec<CopyEntry>,
    /// A hash in chunk names (`[name]-[hash].js`), tsdown's default.
    pub hash: bool,
    /// tsdown's `fixedExtension`: `.mjs`/`.cjs` whatever the package `type`
    /// says. Default true under platform `node`, as tsdown's.
    pub fixed_extension: bool,
    /// `outputOptions.entryFileNames` as a string, over the format's own name.
    pub entry_file_names: Option<String>,
    /// `dts`: declarations asked for (`true` or an object).
    pub dts: bool,
    /// `dts.compilerOptions`: TypeScript options over the tsconfig's for the
    /// declaration emit (`declarationMap: false`, say).
    pub dts_compiler_options: Option<serde_json::Map<String, serde_json::Value>>,
    /// `deps.onlyBundle`: the dependencies allowed into the bundle from
    /// node_modules; `None` for no check.
    pub only_bundle: Option<Vec<Pattern>>,
    /// `treeshake` as written; unset is rolldown's default (on).
    pub treeshake: Option<bool>,
    /// `plugins`: the module the build's plugin host loads.
    pub plugins: PackagePlugins,
}

/// Where a package build's plugins come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackagePlugins {
    /// `oj.plugins.mjs` beside the config when there is one (or the command
    /// line's `--config`).
    Default,
    /// `plugins: false`: none, whatever sits beside the config.
    None,
    /// `plugins: "<file>"`: that module, resolved against the root.
    File(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackagePlatform {
    Node,
    Browser,
    Neutral,
}

/// A specifier pattern as tsdown's `matchPattern` reads it: a string
/// matches the specifier itself or a subpath under it (`jose` matches
/// `jose/jwt`), a RegExp (a `{ __oj_regex__ }` marker, or a string written
/// `/.../flags`) is tested against the whole specifier.
#[derive(Debug, Clone)]
pub enum Pattern {
    Name(String),
    Regex(regex::Regex),
}

impl Pattern {
    pub fn matches(&self, specifier: &str) -> bool {
        match self {
            Pattern::Name(name) => {
                specifier == name
                    || specifier
                        .strip_prefix(name.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            Pattern::Regex(re) => re.is_match(specifier),
        }
    }

    /// A config value as a pattern: a string (a `/source/flags` string is a
    /// RegExp, as tsdown's `resolveRegex` reads it) or a RegExp marker.
    pub fn from_value(value: &serde_json::Value) -> Result<Pattern, String> {
        if let Some((source, flags)) = crate::js_regex_of(value) {
            return regex_pattern(&source, &flags);
        }
        let Some(s) = value.as_str() else {
            return Err(format!("expected a string or a RegExp, found {value}"));
        };
        if let Some(body) = s.strip_prefix('/').filter(|b| b.len() > 1) {
            if let Some(at) = body.rfind('/') {
                let (source, flags) = body.split_at(at);
                let flags = &flags[1..];
                if flags
                    .chars()
                    .all(|c| matches!(c, 'g' | 'i' | 'm' | 's' | 'u' | 'y' | 'd' | 'v'))
                {
                    return regex_pattern(source, flags);
                }
            }
        }
        Ok(Pattern::Name(s.to_string()))
    }
}

fn regex_pattern(source: &str, flags: &str) -> Result<Pattern, String> {
    regex::Regex::new(&crate::inline_flags(source, flags))
        .map(Pattern::Regex)
        .map_err(|e| format!("invalid RegExp /{source}/{flags}: {e}"))
}

fn patterns_of(values: Option<&Vec<serde_json::Value>>, key: &str) -> Result<Vec<Pattern>, String> {
    values
        .map(|v| {
            v.iter()
                .map(Pattern::from_value)
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_else(|| Ok(Vec::new()))
        .map_err(|e| format!("package.{key}: {e}"))
}

/// tsdown's dependency rule (`src/features/deps.ts`, `externalStrategy`):
/// what stays an import of the package's consumer and what is bundled.
#[derive(Debug, Clone, Default)]
pub struct PackageExternals {
    /// `dependencies`, `peerDependencies` and `optionalDependencies` of the
    /// package.json: external, with every subpath.
    pub production_deps: Vec<String>,
    /// `deps.alwaysBundle` (and the deprecated `noExternal`): bundled even
    /// when listed as a dependency.
    pub always_bundle: Vec<Pattern>,
    /// `deps.neverBundle` (and `external`): external whatever the manifest says.
    pub never_bundle: Vec<Pattern>,
    /// `deps.skipNodeModulesBundle`: everything under node_modules external.
    pub skip_node_modules: bool,
}

impl PackageExternals {
    /// Whether `specifier` is external. Asked twice by rolldown: for the
    /// specifier as written (`is_resolved` false) and, when that said no, for
    /// the resolved path; only `skipNodeModulesBundle` has anything to say
    /// about a path.
    pub fn is_external(&self, specifier: &str, is_resolved: bool) -> bool {
        if is_resolved {
            return self.skip_node_modules
                && specifier.contains("/node_modules/")
                && !self.always_bundle.iter().any(|p| p.matches(specifier));
        }
        if specifier.starts_with('.') || specifier.starts_with('/') || specifier.starts_with('\0') {
            return false;
        }
        if self.never_bundle.iter().any(|p| p.matches(specifier)) {
            return true;
        }
        if self.always_bundle.iter().any(|p| p.matches(specifier)) {
            return false;
        }
        let name = package_name_of_specifier(specifier);
        self.production_deps.iter().any(|dep| dep == name)
    }
}

/// The package name of a bare specifier: `@scope/name` or `name`, the
/// subpath dropped (tsdown's `parsePackageSpecifier`).
pub fn package_name_of_specifier(specifier: &str) -> &str {
    let mut parts = specifier.splitn(3, '/');
    let first = parts.next().unwrap_or("");
    if first.starts_with('@') {
        if let Some(second) = parts.next() {
            return &specifier[..first.len() + 1 + second.len()];
        }
    }
    first
}

/// A `copy` entry as written: `from` a file, a directory or a glob pattern
/// relative to the root, `to` a directory relative to the root (the outDir
/// when not given), `flatten: false` keeping a file's directories below
/// the first one, `rename` naming the copy. [`CopyEntry::destination`]
/// applies tsdown's `resolveCopyEntry` to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyEntry {
    pub from: String,
    pub to: Option<String>,
    pub flatten: bool,
    pub rename: Option<String>,
}

impl CopyEntry {
    /// Whether `from` is a glob pattern (tested on the path as written, so
    /// a root with `[` or `*` in it changes nothing).
    pub fn is_glob(&self) -> bool {
        self.from.contains(['*', '?', '['])
    }

    /// The directory copies of this entry go under: `to` under the root,
    /// else `out_dir`.
    pub fn dest_dir(&self, root: &Path, out_dir: &Path) -> PathBuf {
        match &self.to {
            Some(to) => root.join(to),
            None => out_dir.to_path_buf(),
        }
    }

    /// Where `file` (a path relative to the root: `from` itself, or one a
    /// glob matched) is copied to. rollup-plugin-copy's rule, tsdown's:
    /// flattened, or at the top, the file goes straight under the
    /// destination; otherwise its directories past the first come along.
    pub fn destination(&self, file: &Path, root: &Path, out_dir: &Path) -> PathBuf {
        let dest_dir = self.dest_dir(root, out_dir);
        let base = file
            .file_name()
            .map(|b| b.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let dest_folder = if self.flatten || dir.as_os_str().is_empty() {
            dest_dir
        } else {
            let mut comps = dir.components();
            comps.next();
            dest_dir.join(comps.as_path())
        };
        dest_folder.join(self.rename.clone().unwrap_or(base))
    }
}

/// The package builds of `config`, in order; `None` when the config has no
/// `package` section. An `Err` names the key that cannot be read.
pub fn package_builds(config: &OjConfig, root: &Path) -> Result<Option<Vec<PackageBuild>>, String> {
    let sections: Vec<&PackageConfig> = match &config.package {
        None => return Ok(None),
        Some(PackageSection::One(p)) => vec![p.as_ref()],
        Some(PackageSection::Many(ps)) => ps.iter().collect(),
    };
    if sections.is_empty() {
        return Err("package: an empty list builds nothing".into());
    }
    let manifest: Option<serde_json::Value> = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    sections
        .into_iter()
        .map(|p| resolve_package(config, p, root, manifest.as_ref()))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn resolve_package(
    base: &OjConfig,
    p: &PackageConfig,
    root: &Path,
    manifest: Option<&serde_json::Value>,
) -> Result<PackageBuild, String> {
    let entries = named_entries(p.entry.as_ref(), root)?;
    let formats = normalized_formats(p.format.as_ref())?;
    let platform = match p.platform.as_deref() {
        None | Some("node") => PackagePlatform::Node,
        Some("browser") => PackagePlatform::Browser,
        Some("neutral") => PackagePlatform::Neutral,
        Some(other) => {
            return Err(format!(
                "package.platform: unknown platform {other:?} (node, browser, neutral)"
            ))
        }
    };
    let out_dir = p.out_dir.clone().unwrap_or_else(|| "dist".into());

    // tsdown's `target`: as written, `false` for none, unset reads the
    // package's `engines.node` floor; nothing else is lowered.
    let target = match &p.target {
        Some(t) => t.clone(),
        None => manifest
            .and_then(engines_node_target)
            .map(|t| BuildTarget::Targets(StringOrList::One(t)))
            .unwrap_or(BuildTarget::Off),
    };

    let mut define = base.define.clone().unwrap_or_default();
    if let Some(d) = &p.define {
        define.extend(d.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    let deps = p.deps.clone().unwrap_or_default();
    let mut never_bundle = patterns_of(deps.never_bundle.as_ref(), "deps.neverBundle")?;
    if let Some(external) = &p.external {
        if deps.never_bundle.is_some() {
            return Err(
                "package.external and package.deps.neverBundle name the same list; keep one".into(),
            );
        }
        never_bundle = patterns_of(Some(external), "external")?;
    }
    let mut always_bundle = patterns_of(deps.always_bundle.as_ref(), "deps.alwaysBundle")?;
    if let Some(no_external) = &p.no_external {
        if deps.always_bundle.is_some() {
            return Err(
                "package.noExternal and package.deps.alwaysBundle name the same list; keep one"
                    .into(),
            );
        }
        always_bundle = patterns_of(Some(no_external), "noExternal")?;
    }
    let skip_node_modules = deps.skip_node_modules_bundle.unwrap_or(false);
    if skip_node_modules && !always_bundle.is_empty() {
        return Err(
            "package.deps.skipNodeModulesBundle and deps.alwaysBundle cannot be used together"
                .into(),
        );
    }
    let only_bundle = match &deps.only_bundle {
        None | Some(serde_json::Value::Bool(false)) | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Array(a)) => Some(patterns_of(Some(a), "deps.onlyBundle")?),
        Some(v) => Some(patterns_of(Some(&vec![v.clone()]), "deps.onlyBundle")?),
    };
    let production_deps = manifest
        .map(|m| {
            ["dependencies", "peerDependencies", "optionalDependencies"]
                .iter()
                .filter_map(|k| m.get(*k).and_then(|v| v.as_object()))
                .flat_map(|o| o.keys().cloned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let copy = copy_entries(p.copy.as_ref())?;

    let fixed_extension = p
        .fixed_extension
        .unwrap_or(platform == PackagePlatform::Node);
    let entry_file_names = p
        .output_options
        .as_ref()
        .and_then(|o| o.get("entryFileNames"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let plugins = match &p.plugins {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(true)) => {
            PackagePlugins::Default
        }
        Some(serde_json::Value::Bool(false)) => PackagePlugins::None,
        Some(serde_json::Value::String(file)) => {
            let path = root.join(file);
            if !path.is_file() {
                return Err(format!(
                    "package.plugins: `{file}` is not a file under the root"
                ));
            }
            PackagePlugins::File(path)
        }
        Some(other) => {
            return Err(format!(
                "package.plugins: a plugins module path or false, found {other}"
            ))
        }
    };
    let dts = match &p.dts {
        None | Some(serde_json::Value::Null) => manifest.is_some_and(manifest_has_types),
        Some(serde_json::Value::Bool(b)) => *b,
        Some(_) => true,
    };

    let mut config = base.clone();
    config.package = None;
    config.define = (!define.is_empty()).then_some(define);
    config.public_dir = Some(BoolOrString::Bool(false));
    if let Some(tsconfig) = &p.tsconfig {
        config
            .resolve
            .get_or_insert_with(Default::default)
            .tsconfig_file = Some(tsconfig.clone());
    }
    config.build = Some(BuildConfig {
        out_dir: Some(out_dir),
        target: Some(target),
        minify: Some(p.minify.clone().unwrap_or(BoolOrString::Bool(false))),
        sourcemap: p.sourcemap.clone(),
        empty_out_dir: Some(p.clean.unwrap_or(true)),
        lib: Some(LibConfig {
            entry: LibEntry::Named(entries),
            name: p.global_name.clone(),
            formats: Some(formats),
            file_name: None,
            css_file_name: None,
        }),
        copy_public_dir: Some(false),
        ..Default::default()
    });

    Ok(PackageBuild {
        label: p.name.clone(),
        root: root.to_path_buf(),
        config,
        platform,
        externals: PackageExternals {
            production_deps,
            always_bundle,
            never_bundle,
            skip_node_modules,
        },
        copy,
        hash: p.hash.unwrap_or(true),
        fixed_extension,
        entry_file_names,
        dts,
        dts_compiler_options: p
            .dts
            .as_ref()
            .and_then(|d| d.get("compilerOptions"))
            .and_then(|c| c.as_object())
            .cloned(),
        only_bundle,
        treeshake: p.treeshake,
        plugins,
    })
}

/// Whether the manifest publishes types (tsdown's `dts` default): a `types`
/// or `typings` field, or a `types` condition anywhere in `exports`.
fn manifest_has_types(m: &serde_json::Value) -> bool {
    fn exports_types(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Object(o) => {
                o.contains_key("types") || o.values().any(exports_types)
            }
            serde_json::Value::Array(a) => a.iter().any(exports_types),
            _ => false,
        }
    }
    m.get("types").is_some()
        || m.get("typings").is_some()
        || m.get("exports").is_some_and(exports_types)
}

/// `engines.node`'s floor as an oxc target (`node18.0.0`), tsdown's
/// `resolvePackageTarget`: the first version in the range, read as its
/// minimum (`>=18`, `^20.1`, `18.x`, `20 || 22`). None without a usable one.
fn engines_node_target(m: &serde_json::Value) -> Option<String> {
    let range = m.get("engines")?.get("node")?.as_str()?;
    let first = range.split("||").next()?.trim();
    let mut version = String::new();
    let mut seen_digit = false;
    for c in first.chars() {
        if c.is_ascii_digit() {
            seen_digit = true;
            version.push(c);
        } else if c == '.' && seen_digit {
            version.push(c);
        } else if seen_digit {
            break;
        }
    }
    if version.is_empty() || version == "0.0.0" {
        return None;
    }
    let mut parts: Vec<&str> = version.trim_end_matches('.').split('.').collect();
    while parts.len() < 3 {
        parts.push("0");
    }
    Some(format!("node{}", parts[..3].join(".")))
}

/// tsdown's formats, normalized to the library build's: `esm` is `es`,
/// `commonjs` is `cjs`; default `es` alone.
pub fn normalized_formats(format: Option<&StringOrList>) -> Result<Vec<String>, String> {
    let written = format
        .map(|f| f.to_vec())
        .unwrap_or_else(|| vec!["esm".into()]);
    let mut out = Vec::new();
    for f in written {
        let norm = match f.as_str() {
            "es" | "esm" | "module" => "es",
            "cjs" | "commonjs" => "cjs",
            "iife" => "iife",
            "umd" => "umd",
            other => {
                return Err(format!(
                    "package.format: unknown format {other:?} (esm, cjs, iife, umd)"
                ))
            }
        };
        if !out.iter().any(|o| o == norm) {
            out.push(norm.to_string());
        }
    }
    Ok(out)
}

/// The entries by name, tsdown's `resolveEntry`: an object as written; a
/// string or a list named by each file's path from the entries' lowest
/// common directory, without extension (`src/index.ts` and
/// `src/cli/run.ts` are `index` and `cli/run`; one entry is its stem); no
/// entry is `src/index.ts`. Globs are not read yet.
pub fn named_entries(
    entry: Option<&LibEntry>,
    root: &Path,
) -> Result<BTreeMap<String, String>, String> {
    let files: Vec<String> = match entry {
        None => vec!["src/index.ts".into()],
        Some(LibEntry::Named(m)) => {
            if m.is_empty() {
                return Err("package.entry: an empty object names no entry".into());
            }
            if let Some(k) = m.keys().find(|k| k.contains('*')) {
                return Err(format!(
                    "package.entry: glob key {k:?} is not supported yet"
                ));
            }
            return Ok(m.clone());
        }
        Some(LibEntry::One(p)) => vec![p.clone()],
        Some(LibEntry::Many(ps)) => ps.clone(),
    };
    if files.is_empty() {
        return Err("package.entry: an empty list names no entry".into());
    }
    if let Some(g) = files.iter().find(|f| f.contains('*')) {
        return Err(format!(
            "package.entry: glob pattern {g:?} is not supported yet"
        ));
    }
    let absolute: Vec<PathBuf> = files.iter().map(|f| normalize(&root.join(f))).collect();
    let base = common_directory(&absolute);
    let mut out = BTreeMap::new();
    for (file, abs) in files.iter().zip(&absolute) {
        let rel = abs.strip_prefix(&base).unwrap_or(abs);
        let mut name: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if let Some(last) = name.last_mut() {
            if let Some(stem) = Path::new(last).file_stem().and_then(|s| s.to_str()) {
                *last = stem.to_string();
            }
        }
        let name = name.join("/");
        if out.insert(name.clone(), file.clone()).is_some() {
            return Err(format!(
                "package.entry: two entries would be named {name:?}"
            ));
        }
    }
    Ok(out)
}

/// The deepest directory holding every path (tsdown's
/// `lowestCommonAncestor`); one path's own directory. The paths are
/// absolute and already free of `.` and `..` segments.
pub fn common_directory(paths: &[PathBuf]) -> PathBuf {
    let mut common: Option<Vec<Component>> = None;
    for p in paths {
        let dir: Vec<Component> = p
            .parent()
            .map(|d| d.components().collect())
            .unwrap_or_default();
        common = Some(match common {
            None => dir,
            Some(c) => c
                .into_iter()
                .zip(dir)
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a)
                .collect(),
        });
    }
    common.unwrap_or_default().iter().collect()
}

/// `path` with `.` and `..` segments folded, no filesystem access.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn copy_entries(copy: Option<&Vec<serde_json::Value>>) -> Result<Vec<CopyEntry>, String> {
    let mut out = Vec::new();
    for entry in copy.into_iter().flatten() {
        let (froms, to, flatten, rename): (Vec<String>, Option<String>, bool, Option<String>) =
            match entry {
                serde_json::Value::String(s) => (vec![s.clone()], None, true, None),
                serde_json::Value::Object(o) => {
                    let froms = match o.get("from") {
                        Some(serde_json::Value::String(s)) => vec![s.clone()],
                        Some(serde_json::Value::Array(a)) => a
                            .iter()
                            .map(|v| {
                                v.as_str().map(String::from).ok_or_else(|| {
                                    "package.copy: `from` holds a non-string".to_string()
                                })
                            })
                            .collect::<Result<_, _>>()?,
                        _ => return Err("package.copy: an entry needs `from`".into()),
                    };
                    let to = o.get("to").and_then(|v| v.as_str()).map(String::from);
                    let flatten = o.get("flatten").and_then(|v| v.as_bool()).unwrap_or(true);
                    let rename = match o.get("rename") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    Some(_) => return Err("package.copy: `rename` must be a string (a function cannot cross the config)".into()),
                };
                    (froms, to, flatten, rename)
                }
                other => {
                    return Err(format!(
                        "package.copy: expected a string or an object, found {other}"
                    ))
                }
            };
        for from in froms {
            if from.is_empty() {
                return Err("package.copy: an empty `from`".into());
            }
            out.push(CopyEntry {
                from,
                to: to.clone(),
                flatten,
                rename: rename.clone(),
            });
        }
    }
    Ok(out)
}

/// tsdown's output extension (`src/features/output.ts`): es is `.js` for a
/// `type: module` package without `fixedExtension`, else `.mjs`; cjs is
/// `.cjs` under `fixedExtension` or `type: module`, else `.js`; iife and
/// umd are `.js`.
pub fn js_extension(
    format: &str,
    package_type_module: bool,
    fixed_extension: bool,
) -> &'static str {
    match format {
        "es" if !fixed_extension && package_type_module => "js",
        "es" => "mjs",
        "cjs" if fixed_extension || package_type_module => "cjs",
        _ => "js",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(json: &str) -> OjConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn array_entries_are_named_from_their_common_directory() {
        let root = Path::new("/app");
        let one = named_entries(Some(&LibEntry::Many(vec!["src/index.ts".into()])), root).unwrap();
        assert_eq!(one.get("index").map(String::as_str), Some("src/index.ts"));
        let many = named_entries(
            Some(&LibEntry::Many(vec![
                "src/index.ts".into(),
                "src/protocols/mcp/index.ts".into(),
                "./src/cli/run.ts".into(),
            ])),
            root,
        )
        .unwrap();
        assert_eq!(
            many.keys().cloned().collect::<Vec<_>>(),
            ["cli/run", "index", "protocols/mcp/index"]
        );
        let none = named_entries(None, root).unwrap();
        assert_eq!(none.get("index").map(String::as_str), Some("src/index.ts"));
        let named = named_entries(
            Some(&LibEntry::Named(
                [("main".to_string(), "src/a.ts".to_string())].into(),
            )),
            root,
        )
        .unwrap();
        assert_eq!(named.get("main").map(String::as_str), Some("src/a.ts"));
        assert!(named_entries(Some(&LibEntry::Many(vec!["src/*.ts".into()])), root).is_err());
    }

    #[test]
    fn formats_normalize_and_default_to_es() {
        assert_eq!(normalized_formats(None).unwrap(), ["es"]);
        assert_eq!(
            normalized_formats(Some(&StringOrList::Many(vec![
                "cjs".into(),
                "esm".into(),
                "es".into()
            ])))
            .unwrap(),
            ["cjs", "es"]
        );
        assert!(normalized_formats(Some(&StringOrList::One("amd".into()))).is_err());
    }

    #[test]
    fn the_dependency_rule_is_tsdowns() {
        let ext = PackageExternals {
            production_deps: vec!["jose".into(), "@scope/ui".into()],
            always_bundle: vec![Pattern::Name("@scope/ui".into())],
            never_bundle: vec![Pattern::from_value(&serde_json::json!("/^virtual:/")).unwrap()],
            skip_node_modules: false,
        };
        assert!(ext.is_external("jose", false));
        assert!(
            ext.is_external("jose/jwt/verify", false),
            "a subpath of a dependency"
        );
        assert!(
            !ext.is_external("josefine", false),
            "a longer name is another package"
        );
        assert!(
            !ext.is_external("@scope/ui", false),
            "alwaysBundle wins over the manifest"
        );
        assert!(!ext.is_external("@scope/ui/button", false));
        assert!(
            ext.is_external("virtual:thing", false),
            "neverBundle as a /regex/ string"
        );
        assert!(!ext.is_external("./local", false));
        assert!(
            !ext.is_external("lodash", false),
            "a devDependency is bundled"
        );
        assert!(!ext.is_external("/abs/node_modules/lodash/index.js", true));
        let skip = PackageExternals {
            skip_node_modules: true,
            ..Default::default()
        };
        assert!(skip.is_external("/abs/node_modules/lodash/index.js", true));
        assert!(!skip.is_external("/abs/src/a.ts", true));
        // A RegExp written as a string, with JS's escaped slash.
        let escaped = Pattern::from_value(&serde_json::json!(
            "/^@lovable\\.dev\\/vite-tanstack-config/"
        ))
        .unwrap();
        assert!(escaped.matches("@lovable.dev/vite-tanstack-config/vite"));
        assert!(!escaped.matches("@lovable.devx/vite-tanstack-config"));
        assert!(
            matches!(Pattern::from_value(&serde_json::json!("/plain")).unwrap(), Pattern::Name(n) if n == "/plain"),
            "a lone slash is a name, not a RegExp"
        );
    }

    #[test]
    fn package_names_of_specifiers() {
        assert_eq!(package_name_of_specifier("jose"), "jose");
        assert_eq!(package_name_of_specifier("jose/jwt"), "jose");
        assert_eq!(package_name_of_specifier("@scope/ui/button"), "@scope/ui");
        assert_eq!(package_name_of_specifier("@scope"), "@scope");
    }

    #[test]
    fn extensions_follow_tsdowns_table() {
        assert_eq!(js_extension("es", true, false), "js");
        assert_eq!(js_extension("es", true, true), "mjs");
        assert_eq!(js_extension("es", false, false), "mjs");
        assert_eq!(js_extension("cjs", true, false), "cjs");
        assert_eq!(js_extension("cjs", false, false), "js");
        assert_eq!(js_extension("cjs", false, true), "cjs");
        assert_eq!(js_extension("iife", true, true), "js");
    }

    #[test]
    fn engines_node_becomes_the_target() {
        let t = |e: &str| engines_node_target(&serde_json::json!({ "engines": { "node": e } }));
        assert_eq!(t(">=18.17.0").as_deref(), Some("node18.17.0"));
        assert_eq!(t("^20.1").as_deref(), Some("node20.1.0"));
        assert_eq!(t("20 || 22").as_deref(), Some("node20.0.0"));
        assert_eq!(t("*"), None);
        assert_eq!(engines_node_target(&serde_json::json!({})), None);
    }

    #[test]
    fn a_section_resolves_to_a_library_config_with_tsdowns_defaults() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{"name":"@x/pkg","type":"module","dependencies":{"jose":"^5"},"peerDependencies":{"react":"*"},"devDependencies":{"vitest":"*"},"exports":{".":{"types":"./dist/index.d.ts"}}}"#,
        )
        .unwrap();
        let config = cfg(
            r#"{"define":{"__A__":"1"},"package":{"entry":["src/index.ts","src/cli/main.ts"],"format":["cjs","esm"],"fixedExtension":false,"define":{"__B__":"2"},"deps":{"alwaysBundle":["parse5"]},"copy":["README.md",{"from":"src/types.d.ts","to":"dist/types"}]}}"#,
        );
        let builds = package_builds(&config, root.path()).unwrap().unwrap();
        assert_eq!(builds.len(), 1);
        let b = &builds[0];
        let lib = b.config.build.as_ref().unwrap().lib.as_ref().unwrap();
        assert!(
            matches!(&lib.entry, LibEntry::Named(m) if m.len() == 2 && m.contains_key("cli/main"))
        );
        assert_eq!(
            lib.formats.as_deref(),
            Some(&["cjs".to_string(), "es".to_string()][..])
        );
        let build = b.config.build.as_ref().unwrap();
        assert_eq!(build.out_dir.as_deref(), Some("dist"));
        assert!(
            matches!(build.minify, Some(BoolOrString::Bool(false))),
            "tsdown does not minify"
        );
        assert!(
            matches!(build.target, Some(BuildTarget::Off)),
            "no lowering without engines.node"
        );
        assert_eq!(build.empty_out_dir, Some(true), "clean");
        assert!(matches!(
            b.config.public_dir,
            Some(BoolOrString::Bool(false))
        ));
        assert!(b.config.package.is_none());
        let define = b.config.define.as_ref().unwrap();
        assert_eq!(
            define.len(),
            2,
            "the top-level define and the package's merge"
        );
        assert_eq!(b.platform, PackagePlatform::Node);
        assert!(!b.fixed_extension);
        assert!(b.dts, "exports names types, so dts defaults on");
        assert_eq!(b.externals.production_deps, ["jose", "react"]);
        assert!(!b.externals.is_external("parse5", false));
        assert!(b.externals.is_external("react/jsx-runtime", false));
        assert_eq!(b.copy.len(), 2);
        assert_eq!(b.root, root.path());
        let (r, out) = (root.path(), root.path().join("build"));
        assert_eq!(
            b.copy[0].destination(Path::new("README.md"), r, &out),
            out.join("README.md"),
            "no `to`: the outDir the build writes to"
        );
        assert_eq!(
            b.copy[1].destination(Path::new("src/types.d.ts"), r, &out),
            r.join("dist/types/types.d.ts")
        );
        let deep = CopyEntry {
            from: "src/a/b/c.txt".into(),
            to: None,
            flatten: false,
            rename: Some("d.txt".into()),
        };
        assert_eq!(
            deep.destination(Path::new("src/a/b/c.txt"), r, &out),
            out.join("a/b/d.txt"),
            "flatten: false keeps the directories past the first; rename names the copy"
        );
        assert!(
            !deep.is_glob()
                && CopyEntry {
                    from: "src/**/*.d.ts".into(),
                    ..deep.clone()
                }
                .is_glob()
        );

        // A list is several builds, each its own clean setting.
        let config = cfg(
            r#"{"package":[{"entry":"src/index.ts"},{"entry":{"index.workerd":"src/index.ts"},"clean":false,"platform":"browser"}]}"#,
        );
        let builds = package_builds(&config, root.path()).unwrap().unwrap();
        assert_eq!(builds.len(), 2);
        assert_eq!(
            builds[1].config.build.as_ref().unwrap().empty_out_dir,
            Some(false)
        );
        assert_eq!(builds[1].platform, PackagePlatform::Browser);
        assert!(
            !builds[1].fixed_extension,
            "fixedExtension defaults off outside node"
        );
        assert!(builds[0].fixed_extension, "and on under node");

        assert!(
            package_builds(&cfg(r#"{"build":{"lib":{"entry":"a.ts"}}}"#), root.path())
                .unwrap()
                .is_none()
        );
        assert!(package_builds(&cfg(r#"{"package":[]}"#), root.path()).is_err());
        assert!(package_builds(&cfg(r#"{"package":{"platform":"deno"}}"#), root.path()).is_err());
    }

    #[test]
    fn plugins_name_a_module_under_the_root_or_none() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{"name":"p","type":"module"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join("build")).unwrap();
        std::fs::write(
            root.path().join("build/oj.plugins.cli.mjs"),
            "export default [];\n",
        )
        .unwrap();
        let builds = package_builds(
            &cfg(
                r#"{"package":[{"name":"lib"},{"name":"cli","plugins":"build/oj.plugins.cli.mjs","clean":false},{"name":"bare","plugins":false,"clean":false}]}"#,
            ),
            root.path(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(builds[0].plugins, PackagePlugins::Default);
        assert_eq!(
            builds[1].plugins,
            PackagePlugins::File(root.path().join("build/oj.plugins.cli.mjs"))
        );
        assert_eq!(builds[2].plugins, PackagePlugins::None);
        let err = package_builds(
            &cfg(r#"{"package":{"plugins":"missing.mjs"}}"#),
            root.path(),
        )
        .unwrap_err();
        assert!(
            err.contains("package.plugins") && err.contains("missing.mjs"),
            "{err}"
        );
        let err = package_builds(&cfg(r#"{"package":{"plugins":3}}"#), root.path()).unwrap_err();
        assert!(err.contains("package.plugins"), "{err}");
    }
}
