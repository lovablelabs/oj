//! Vite's exports-first entry for a directory reached by path.
//!
//! Vite resolves such a directory through its manifest's `exports["."]` before
//! the mainFields walk (resolvePackageEntry); Node, and so oxc_resolver, binds
//! `exports` only at a package-name boundary. Once `exports` names an entry,
//! Vite never falls back to mainFields: a missing target or no derivable "."
//! target goes to `index.*`, then fails.

use std::path::{Path, PathBuf};

use oxc_resolver::{ImportsExportsEntry, ImportsExportsKind, PackageJson, Resolution, Resolver};

use crate::spec::{lexical_join, strip_query};

/// How the directory-entry override landed for a specifier.
pub(crate) enum DirectoryEntry {
    /// Not a directory hit, or the manifest has no truthy `exports`.
    NotApplicable,
    /// The exports root target, or the directory's index when it is missing.
    Resolved(PathBuf),
    /// Neither the exports target nor an index exists.
    Unresolvable(PathBuf),
}

/// Applies the override when `resolution` came out of a directory the
/// path-shaped `specifier` named. Only real directory hits read a manifest: an
/// exact file hit is the equality case and an extensionless hit never lands
/// inside its own specifier's directory. Symlinked directories miss the
/// lexical gate and keep Node's behavior.
pub(crate) fn directory_entry(
    resolver: &Resolver,
    base: &Path,
    specifier: &str,
    resolution: &Resolution,
) -> DirectoryEntry {
    let path_shaped =
        specifier.starts_with("./") || specifier.starts_with("../") || specifier.starts_with('/');
    if !path_shaped {
        return DirectoryEntry::NotApplicable;
    }
    let resolved = resolution.path();
    let specifier = strip_query(specifier);
    // A directory hit lands inside the directory the specifier names, so
    // that directory's name is an ancestor's: the common file hit (`./a`
    // to `a.ts`, `./a.ts` to itself) is told apart by the name alone.
    if !names_an_ancestor(specifier, resolved) {
        return DirectoryEntry::NotApplicable;
    }
    let dir = lexical_join(base, specifier);
    if resolved == dir || !resolved.starts_with(&dir) {
        return DirectoryEntry::NotApplicable;
    }
    let read;
    let exports = match nearest_manifest(resolution, &dir) {
        Nearest::Dir(manifest) => match manifest.exports() {
            // `null`, a boolean and a number read alike here; the file tells
            // them apart (Vite's `if (data.exports)`).
            Some(exports) if exports.kind() != ImportsExportsKind::Invalid => {
                if exports.as_string() == Some("") {
                    return DirectoryEntry::NotApplicable;
                }
                Exports::Parsed(exports)
            }
            Some(_) => match manifest_exports(&dir) {
                Some(exports) => {
                    read = exports;
                    Exports::Read(&read)
                }
                None => return DirectoryEntry::NotApplicable,
            },
            None => return DirectoryEntry::NotApplicable,
        },
        Nearest::None => return DirectoryEntry::NotApplicable,
        Nearest::Unknown => match manifest_exports(&dir) {
            Some(exports) => {
                read = exports;
                Exports::Read(&read)
            }
            None => return DirectoryEntry::NotApplicable,
        },
    };
    let conditions = &resolver.options().condition_names;
    let entry = exports_dot_target(&exports, conditions)
        .and_then(|target| resolver.resolve(&dir, &target).ok())
        .or_else(|| resolver.resolve(&dir, "./index").ok());
    match entry {
        Some(resolution) => DirectoryEntry::Resolved(resolution.full_path()),
        None => DirectoryEntry::Unresolvable(dir),
    }
}

/// Whether the directory `specifier` names, by its last segment, is one of
/// `resolved`'s ancestors. A specifier that ends in `.` or `..` names no
/// directory by name and passes.
fn names_an_ancestor(specifier: &str, resolved: &Path) -> bool {
    match specifier.trim_end_matches('/').rsplit('/').next() {
        Some(name) if !name.is_empty() && name != "." && name != ".." => resolved
            .ancestors()
            .skip(1)
            .any(|dir| dir.file_name().is_some_and(|file_name| file_name == name)),
        _ => true,
    }
}

/// `dir/package.json`, as far as the resolution tells without reading it.
enum Nearest<'a> {
    /// The manifest oxc found for the file is the directory's own.
    Dir(&'a PackageJson),
    /// The directory has none.
    None,
    /// The resolution does not say; the file decides.
    Unknown,
}

/// What `dir/package.json` is from the manifest the resolution carries.
/// Outside node_modules that is the nearest one above the file, and `dir`
/// is above the file too: the directory's own manifest is the one found, or
/// one below the found one, or does not exist. Inside node_modules it is the
/// package's root manifest, which says nothing of a directory under it.
fn nearest_manifest<'a>(resolution: &'a Resolution, dir: &Path) -> Nearest<'a> {
    let in_node_modules = resolution
        .path()
        .components()
        .any(|c| c.as_os_str() == "node_modules");
    match resolution.package_json() {
        Some(manifest) if manifest.path().parent() == Some(dir) || manifest.directory() == dir => {
            Nearest::Dir(manifest)
        }
        Some(manifest) => {
            let above = manifest
                .path()
                .parent()
                .is_some_and(|found| dir.starts_with(found));
            if above && !in_node_modules {
                Nearest::None
            } else {
                Nearest::Unknown
            }
        }
        None if !in_node_modules => Nearest::None,
        None => Nearest::Unknown,
    }
}

/// `dir/package.json`'s `exports` when JS-truthy (Vite's `if (data.exports)`).
fn manifest_exports(dir: &Path) -> Option<serde_json::Value> {
    let bytes = std::fs::read(dir.join("package.json")).ok()?;
    let mut manifest: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    match manifest.get_mut("exports")?.take() {
        serde_json::Value::Null | serde_json::Value::Bool(false) => None,
        serde_json::Value::String(s) if s.is_empty() => None,
        exports => Some(exports),
    }
}

/// An `exports` value, as oxc parsed the manifest or as it was read here.
#[derive(Clone)]
enum Exports<'a> {
    Parsed(ImportsExportsEntry<'a>),
    Read(&'a serde_json::Value),
}

impl<'a> Exports<'a> {
    fn string(&self) -> Option<&'a str> {
        match self {
            Exports::Parsed(entry) => entry.as_string(),
            Exports::Read(value) => value.as_str(),
        }
    }

    fn array(&self) -> Option<Vec<Exports<'a>>> {
        match self {
            Exports::Parsed(entry) => entry
                .as_array()
                .map(|entries| entries.iter().map(Exports::Parsed).collect()),
            Exports::Read(value) => value
                .as_array()
                .map(|entries| entries.iter().map(Exports::Read).collect()),
        }
    }

    /// The object's entries in source order, which holds in either parse
    /// (oxc_resolver enables serde_json's preserve_order).
    fn object(&self) -> Option<Vec<(&'a str, Exports<'a>)>> {
        match self {
            Exports::Parsed(entry) => entry.as_map().map(|map| {
                map.iter()
                    .map(|(key, value)| (key, Exports::Parsed(value)))
                    .collect()
            }),
            Exports::Read(value) => value.as_object().map(|map| {
                map.iter()
                    .map(|(key, value)| (key.as_str(), Exports::Read(value)))
                    .collect()
            }),
        }
    }
}

/// Node's PACKAGE_EXPORTS_RESOLVE for the "." subpath under `conditions` plus
/// the always-matching "default", walking condition maps in source order and
/// arrays first-hit (Vite's resolveExportsOrImports). A bare string target
/// (`"lib.js"`) is joined onto the directory like Vite does.
fn exports_dot_target(exports: &Exports<'_>, conditions: &[String]) -> Option<String> {
    if let Some(target) = exports.string() {
        return match target {
            "" => None,
            _ if target.starts_with("./") || target.starts_with("../") => Some(target.to_string()),
            _ => Some(format!("./{target}")),
        };
    }
    if let Some(entries) = exports.array() {
        return entries
            .iter()
            .find_map(|entry| exports_dot_target(entry, conditions));
    }
    let map = exports.object()?;
    // Subpath map (dotted keys) or condition map; Node forbids mixing.
    if map.iter().any(|(key, _)| key.starts_with('.')) {
        let (_, dot) = map.iter().find(|(key, _)| *key == ".")?;
        return exports_dot_target(dot, conditions);
    }
    map.iter().find_map(|(key, value)| {
        (*key == "default" || conditions.iter().any(|c| c == key))
            .then(|| exports_dot_target(value, conditions))
            .flatten()
    })
}
