// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub mod config_extract;
pub mod integrity;
pub mod start_bundle;
pub mod store;

use serde::{Deserialize, Serialize};

pub mod start_codegen;

pub const CACHE_ROOT_VERSION: u32 = 1;

/// Where everything oj caches for an app goes.
///
/// `<app>/.oj-cache` by default, and `OJ_CACHE_DIR` when the caller has
/// somewhere else for it. A build system serving a source tree it does not own
/// -- read-only, shared between concurrent builds, or checked for cleanliness
/// afterwards -- needs the writes to land outside it, and `OJ_SSR_BRIDGE_DIR`
/// already works this way for the SSR bridge.
///
/// The version segment is appended either way: it is what makes an older
/// layout inert rather than misread, and a caller pointing at one directory for
/// several apps still gets that.
pub fn cache_root(app_root: &Path) -> PathBuf {
    cache_root_in(app_root, oj_env::get().knobs.cache_dir.as_deref())
}

/// [`cache_root`] with `OJ_CACHE_DIR` given as `dir`.
pub fn cache_root_in(app_root: &Path, dir: Option<&Path>) -> PathBuf {
    cache_base_in(app_root, dir).join(format!("v{CACHE_ROOT_VERSION}"))
}

/// The directory `cache_root` versions inside. Callers that manage the cache
/// area itself -- creating it, marking it ignored, healing an older layout --
/// want this rather than the versioned path, and they have to agree with
/// `cache_root` about where it is.
pub fn cache_base(app_root: &Path) -> PathBuf {
    cache_base_in(app_root, oj_env::get().knobs.cache_dir.as_deref())
}

/// [`cache_base`] with `OJ_CACHE_DIR` given as `dir` (an empty one is unset).
pub fn cache_base_in(app_root: &Path, dir: Option<&Path>) -> PathBuf {
    match dir {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => app_root.join(".oj-cache"),
    }
}

const LEGACY_TOP_LEVEL: &[&str] = &[
    "start",
    "start-codegen",
    "start-bundle",
    "config-extract",
    "ssr",
    "deps",
    "v8",
    "graph-snapshot.json",
    "css-sidecar.mjs",
    "svelte-compile.mjs",
    "css-preprocess.mjs",
    "tailwind-sidecar.mjs",
    "oj-vite-config.mjs",
    "oj-vite-extract.mjs",
    "plugin-host.mjs",
    "optimize-deps.mjs",
    "ssr-env.json",
    "ssr-load-pack.jsonl",
    "ssr-resolve.jsonl",
    "ssr-bridge-pack.jsonl",
];

/// Removes what pre-versioned layouts left at the top of the cache base:
/// the names in `LEGACY_TOP_LEVEL` and the old two-hex-digit shard dirs.
/// Anything else (including the versioned root) is left alone.
pub fn heal_legacy_layout(app_root: &Path) {
    let root = cache_base(app_root);
    for name in LEGACY_TOP_LEVEL {
        let path = root.join(name);
        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.len() == 2 && is_lower_hex(name) && e.path().is_dir() {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// blake3 over `fields` joined by NUL bytes. The separators keep field
/// boundaries unambiguous ("a","bc" vs "ab","c").
/// A module source's content hash, the part of a compile key that costs
/// reading the whole source: computed once per compile and handed to
/// [`module_key`] for every key derived from it.
pub type SourceHash = [u8; 32];

pub fn source_hash(source: &[u8]) -> SourceHash {
    *blake3::hash(source).as_bytes()
}

/// The dev server's in-memory module cache key: the compile mode (with the
/// import stamps and the other inputs the server folds in), the served url
/// and the source's hash. The digest itself: the server compares and
/// copies keys on every request, and writes none to disk.
pub type ModuleKey = [u8; 32];

pub fn module_key(source: &SourceHash, url: &str, mode: &str) -> ModuleKey {
    *hash_nul_joined(&[mode.as_bytes(), url.as_bytes(), source]).as_bytes()
}

pub(crate) fn hash_nul_joined(fields: &[&[u8]]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            hasher.update(&[0]);
        }
        hasher.update(field);
    }
    hasher.finalize()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CachedModule {
    pub code: String,
    /// Raw sourcemap JSON; encoded to a data URL at serve time (Vite's
    /// genSourceMapUrl shape), so caches retain 25% fewer map bytes.
    pub map_json: Option<String>,
    pub imports: Vec<String>,
    pub is_boundary: bool,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub require_map: Vec<(String, String)>,
    #[serde(default)]
    pub css_exports: Vec<(String, String)>,
    #[serde(default)]
    pub fs_allow: Vec<String>,
    #[serde(default)]
    pub watch_files: Vec<String>,
    /// Per import (served url), the binding names this module uses from it
    /// (Vite's `importedBindings`), for partial-accept (`acceptExports`)
    /// propagation decisions.
    #[serde(default)]
    pub import_bindings: Vec<(String, Vec<String>)>,
    /// `Some` when the module references `import.meta.hot`: it gets a hot
    /// context, and these are the `accept` declarations for the module graph.
    #[serde(default)]
    pub hot: Option<HotMeta>,
    /// The StyleX rules the module compiled to, so a cache hit can restore
    /// its part of the stylesheet without recompiling.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stylex_rules: Vec<oj_stylex::rules::StylexRule>,
    /// Constructive trace (pulp P2): files a plugin hook actually READ while
    /// producing this entry, beyond the module source the key already covers.
    /// A warm hit re-verifies every row; any mismatch (edited, deleted) is a
    /// miss, never a stale serve. Empty for the vast majority of modules, so
    /// verification costs nothing where plugins did nothing.
    #[serde(default)]
    pub trace: Vec<TraceRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TraceRow {
    /// The file's identity: absolute in memory, `ws:`/`mono:`-relative in the
    /// stored form (see `relocated_for_store`).
    pub id: String,
    /// blake3 of the file's content at build time.
    pub digest: String,
}

impl CachedModule {
    /// The on-disk form: absolute paths under `root` become `ws:<rel>` so the
    /// stored artifact means the same thing in every worktree. Fields it
    /// covers are the metadata paths oj itself consumes (`fs_allow`,
    /// `watch_files`); anything not under the root stays absolute, which
    /// keeps the entry correct and merely non-shareable. `rehome` is the
    /// inverse, applied on read against the reading worktree's root.
    pub fn relocated_for_store(&self, root: &Path, workspace: &Path) -> CachedModule {
        let mut out = self.clone();
        let relocate = |entry: &mut String| {
            // Glob rows carry their pattern behind a `glob:` tag; the inner
            // pattern relocates like a path.
            let (prefix, inner) = match entry.strip_prefix("glob:") {
                Some(inner) => ("glob:", inner.to_string()),
                None => ("", entry.clone()),
            };
            if let Some(rel) = crate::store::rel_key(root, Path::new(&inner)) {
                *entry = format!("{prefix}ws:{rel}");
            } else if let Some(rel) = crate::store::rel_key(workspace, Path::new(&inner)) {
                *entry = format!("{prefix}mono:{rel}");
            }
        };
        for list in [&mut out.fs_allow, &mut out.watch_files] {
            for entry in list.iter_mut() {
                relocate(entry);
            }
        }
        for row in &mut out.trace {
            relocate(&mut row.id);
        }
        out
    }

    /// Expand `ws:<rel>` metadata paths against this worktree's root: the
    /// read-side inverse of `relocated_for_store`.
    pub fn rehomed(&self, root: &Path, workspace: &Path) -> CachedModule {
        let mut out = self.clone();
        let rehome = |entry: &mut String| {
            let (prefix, inner) = match entry.strip_prefix("glob:") {
                Some(inner) => ("glob:", inner.to_string()),
                None => ("", entry.clone()),
            };
            if let Some(rel) = inner.strip_prefix("ws:") {
                *entry = format!("{prefix}{}", root.join(rel).to_string_lossy());
            } else if let Some(rel) = inner.strip_prefix("mono:") {
                *entry = format!("{prefix}{}", workspace.join(rel).to_string_lossy());
            }
        };
        for list in [&mut out.fs_allow, &mut out.watch_files] {
            for entry in list.iter_mut() {
                rehome(entry);
            }
        }
        for row in &mut out.trace {
            rehome(&mut row.id);
        }
        out
    }

    /// True when nothing in the stored form still points into a specific
    /// worktree: the admission test for a shared store. Checks the metadata
    /// paths and the rewritten import URLs (`/@fs/<abs>` pins an artifact to
    /// one checkout; `importer=` hex params are covered by their own `ws:`
    /// encoding at generation time).
    pub fn is_relocatable(&self) -> bool {
        let path_free = |s: &str| {
            let s = s.strip_prefix("glob:").unwrap_or(s);
            s.starts_with("ws:") || s.starts_with("mono:") || !Path::new(s).is_absolute()
        };
        // Served-URL fields: /@fs/<abs> and /@oj-pkg/<hex abs> pin an entry
        // to one checkout (the latter hex-encodes an absolute entry path).
        // /@fs/@mono/<rel> is the workspace-relative form: the serving
        // worktree resolves it against its OWN workspace root, so it does
        // not pin.
        let pinned_url = |s: &str| {
            (s.starts_with("/@fs/") && !s.starts_with("/@fs/@mono/")) || s.starts_with("/@oj-pkg/")
        };
        self.fs_allow.iter().all(|p| path_free(p))
            && self.watch_files.iter().all(|p| path_free(p))
            && self.trace.iter().all(|row| path_free(&row.id))
            && !self.imports.iter().any(|i| pinned_url(i))
            && !self
                .require_map
                .iter()
                .any(|(_, target)| pinned_url(target))
            && !code_pins(&self.code)
            && !self.code.contains("/@oj-pkg/")
    }
}

/// True when `code` contains a worktree-pinning `/@fs/` reference: any
/// occurrence NOT in the workspace-relative `/@fs/@mono/` form.
fn code_pins(code: &str) -> bool {
    let mut rest = code;
    while let Some(i) = rest.find("/@fs/") {
        let after = &rest[i + "/@fs/".len()..];
        if !after.starts_with("@mono/") {
            return true;
        }
        rest = after;
    }
    false
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HotMeta {
    pub self_accept: bool,
    /// Served urls of the dependencies this module accepts updates for.
    pub deps: Vec<String>,
    /// `acceptExports(names)`: the module is a boundary only for changes its
    /// importers reach through these exports (Vite's `acceptedHmrExports`).
    #[serde(default)]
    pub accepted_exports: Option<Vec<String>>,
}

/// The persistent module cache: the dev server's compiled modules on disk,
/// so a restart, a second worktree or a fresh sandbox serves what an earlier
/// process compiled (see [`store`]). An entry is written under its memory key
/// ([`module_key`]) salted with everything else that shapes compiled output
/// (the tool version, the defines, the config graph), so a stale entry is a
/// miss, never a wrong hit.
pub struct PersistentCache {
    /// The per-app home: entries whose stored form still pins a worktree
    /// (`/@fs/` imports, absolute metadata) live here and nowhere else.
    dir: PathBuf,
    /// The shared per-user modules directory. Entries that pass
    /// [`CachedModule::is_relocatable`] are written here, where every
    /// worktree (and every app whose salted key matches) can hit them.
    shared: Option<PathBuf>,
    salt: String,
}

/// Bumped whenever the meaning of a stored [`CachedModule`] changes, so an
/// older entry is never deserialized with the new meaning.
pub const CACHE_FORMAT: u32 = 9;

impl PersistentCache {
    pub fn new(dir: PathBuf, tool_version: &str) -> Self {
        Self {
            dir,
            shared: None,
            salt: format!("{tool_version}:{CACHE_FORMAT}"),
        }
    }

    /// Attaches the shared modules directory. Callers hand entries to `put`
    /// in their stored (`ws:`-relative) form; `put` admits them to the shared
    /// directory only when nothing in that form still points into a specific
    /// worktree.
    pub fn with_shared(mut self, shared: Option<PathBuf>) -> Self {
        self.shared = shared;
        self
    }

    /// Compiled modules embed inlined `import.meta.env` values, so anything
    /// that changes the defines (dotenv edits, process env, plugin config()
    /// mutations) must land in the salt or warm restarts serve stale env.
    pub fn with_salt_extra(mut self, extra: &str) -> Self {
        self.salt.push(':');
        self.salt.push_str(extra);
        self
    }

    /// The name an entry is stored under: its memory key under this cache's
    /// salt, as hex. Two processes agree on it when they agree on every
    /// input the salt covers, which is what lets a worktree hit another's
    /// entry.
    pub fn disk_key(&self, key: &ModuleKey) -> String {
        hash_nul_joined(&[self.salt.as_bytes(), key])
            .to_hex()
            .to_string()
    }

    pub fn get(&self, key: &str) -> Option<CachedModule> {
        // Shared first: relocatable entries (most of a typical app) are
        // written there. A corrupt entry is removed from whichever directory
        // held it and reads fall through.
        if let Some(path) = self.shared.as_deref().and_then(|s| Self::path_in(s, key)) {
            let found: Option<CachedModule> = integrity::read_json_or_remove(&path);
            if let Some(module) = found {
                // The shared directory is every worktree's: an entry that still
                // points into one checkout (another oj's write, a damaged
                // store) is dropped, never served, whatever `put` admitted.
                if module.is_relocatable() {
                    return Some(module);
                }
                let _ = fs::remove_file(&path);
            }
        }
        integrity::read_json_or_remove(&Self::path_in(&self.dir, key)?)
    }

    pub fn put(&self, key: &str, module: &CachedModule) {
        // Admission control for the shared store: only an entry whose stored
        // form carries no worktree-specific path may leave this app's cache.
        // Everything else stays correct and local.
        let bytes = serde_json::to_vec(module).unwrap_or_default();
        if let Some(shared) = self.shared.as_deref().filter(|_| module.is_relocatable()) {
            if Self::write_in(shared, key, &bytes) {
                return;
            }
            // A store that cannot be written (another user's, a read-only
            // mount) costs sharing, never this app's own warm restarts.
        }
        Self::write_in(&self.dir, key, &bytes);
    }

    /// Writes the entry to this app's own cache only, whatever its stored
    /// form admits: for an entry the caller knows names the checkout where
    /// [`CachedModule::is_relocatable`] cannot see it (its debug info).
    pub fn put_local(&self, key: &str, module: &CachedModule) {
        let bytes = serde_json::to_vec(module).unwrap_or_default();
        Self::write_in(&self.dir, key, &bytes);
    }

    /// Writes the entry under `dir`, through a temp file and a rename, so a
    /// reader never sees a partial one. False when nothing landed.
    fn write_in(dir: &Path, key: &str, bytes: &[u8]) -> bool {
        let Some(path) = Self::path_in(dir, key) else {
            return false;
        };
        let Some(parent) = path.parent() else {
            return false;
        };
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
        // Per-write sequence: threads of one process may put the same key
        // concurrently and must not share a temp file.
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
        integrity::write_via_tmp(&tmp, &path, bytes).is_ok()
    }

    /// `<dir>/<key[..2]>/<key>.json`; `None` for anything but a lowercase
    /// blake3 hex digest, so a key can never escape the cache dir.
    fn path_in(dir: &Path, key: &str) -> Option<PathBuf> {
        if key.len() != 64 || !is_lower_hex(key) {
            return None;
        }
        Some(dir.join(&key[..2]).join(format!("{key}.json")))
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache(label: &str) -> PersistentCache {
        let dir =
            std::env::temp_dir().join(format!("oj-cache-test-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        PersistentCache::new(dir, "0.0.1-test")
    }

    /// A disk key for `source` at `url`, under `cache`'s salt.
    fn disk_key(cache: &PersistentCache, source: &[u8], url: &str, mode: &str) -> String {
        cache.disk_key(&module_key(&source_hash(source), url, mode))
    }

    fn sample() -> CachedModule {
        CachedModule {
            code: "export const x = 1;".into(),
            map_json: Some("data:application/json;base64,e30=".into()),
            imports: vec!["/node_modules/react/index.js".into()],
            is_boundary: true,
            kind: "esm".into(),
            require_map: vec![("react".into(), "/node_modules/react/index.js".into())],
            css_exports: Vec::new(),
            fs_allow: Vec::new(),
            watch_files: Vec::new(),
            import_bindings: Vec::new(),
            hot: None,
            stylex_rules: Vec::new(),
            trace: Vec::new(),
        }
    }

    #[test]
    fn module_key_changes_with_every_input_and_keeps_field_boundaries() {
        let hash = source_hash(b"source");
        let base = module_key(&hash, "/src/App.tsx", "dev");
        assert_eq!(
            base,
            module_key(&source_hash(b"source"), "/src/App.tsx", "dev")
        );
        assert_ne!(
            base,
            module_key(&source_hash(b"source2"), "/src/App.tsx", "dev"),
            "content"
        );
        assert_ne!(base, module_key(&hash, "/src/Other.tsx", "dev"), "url");
        assert_ne!(base, module_key(&hash, "/src/App.tsx", "dev@5"), "mode");
        // The NUL separators keep "a","bc" apart from "ab","c".
        assert_ne!(module_key(&hash, "a", "bc"), module_key(&hash, "ab", "c"));
    }

    #[test]
    fn the_disk_key_moves_with_the_version_and_every_salt() {
        let cache = temp_cache("keys");
        let base = disk_key(&cache, b"source", "/src/App.tsx", "dev");
        assert_eq!(base, disk_key(&cache, b"source", "/src/App.tsx", "dev"));
        assert_ne!(
            base,
            disk_key(&cache, b"source2", "/src/App.tsx", "dev"),
            "content"
        );
        assert_ne!(
            base,
            disk_key(&cache, b"source", "/src/Other.tsx", "dev"),
            "url"
        );
        assert_ne!(
            base,
            disk_key(&cache, b"source", "/src/App.tsx", "prod"),
            "mode"
        );
        let other_version = PersistentCache::new(std::env::temp_dir(), "9.9.9");
        assert_ne!(
            base,
            disk_key(&other_version, b"source", "/src/App.tsx", "dev"),
            "version"
        );
        let salted = PersistentCache::new(std::env::temp_dir(), "9.9.9").with_salt_extra("env-a");
        let resalted = PersistentCache::new(std::env::temp_dir(), "9.9.9").with_salt_extra("env-b");
        assert_ne!(
            disk_key(&salted, b"source", "/src/App.tsx", "dev"),
            disk_key(&resalted, b"source", "/src/App.tsx", "dev"),
            "env defines salt"
        );
        // Two caches with one salt agree on the name: the sharing contract.
        let twin = PersistentCache::new(std::env::temp_dir(), "0.0.1-test");
        assert_eq!(base, disk_key(&twin, b"source", "/src/App.tsx", "dev"));
    }

    #[test]
    fn roundtrip() {
        let cache = temp_cache("roundtrip");
        let key = disk_key(&cache, b"source", "/src/App.tsx", "dev");
        assert_eq!(cache.get(&key), None);
        cache.put(&key, &sample());
        assert_eq!(cache.get(&key), Some(sample()));
    }

    #[test]
    fn corrupt_entries_are_dropped_not_served() {
        let cache = temp_cache("corrupt");
        let key = disk_key(&cache, b"s", "/u", "dev");
        cache.put(&key, &sample());
        let path = PersistentCache::path_in(&cache.dir, &key).unwrap();
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(cache.get(&key), None);
        assert!(!path.exists(), "corrupt entry must be removed");
    }

    #[test]
    fn shards_by_key_prefix_and_leaves_no_temp_file() {
        let cache = temp_cache("shard");
        let key = disk_key(&cache, b"s", "/u", "dev");
        cache.put(&key, &sample());
        let path = PersistentCache::path_in(&cache.dir, &key).unwrap();
        assert_eq!(
            path.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            &key[..2]
        );
        assert!(path.exists());
        let shard = path.parent().unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(shard)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files must be renamed away: {leftovers:?}"
        );
    }

    #[test]
    fn a_key_that_is_no_digest_names_no_file() {
        let cache = temp_cache("escape");
        cache.put("../../etc/passwd", &sample());
        assert_eq!(cache.get("../../etc/passwd"), None);
        assert!(!cache.dir.exists(), "nothing written for a bad key");
    }

    #[test]
    fn cache_root_is_versioned() {
        let root = cache_root_in(Path::new("/app"), None);
        assert_eq!(
            root,
            Path::new("/app")
                .join(".oj-cache")
                .join(format!("v{CACHE_ROOT_VERSION}"))
        );
    }

    #[test]
    fn heal_removes_legacy_layout_and_keeps_the_rest() {
        let app = std::env::temp_dir().join(format!("oj-heal-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&app);
        let cache = app.join(".oj-cache");
        for dir in ["start/ssr-bridge", "start-bundle", "deps", "ab", "3f"] {
            fs::create_dir_all(cache.join(dir)).unwrap();
        }
        for file in ["ssr-resolve.jsonl", "graph-snapshot.json"] {
            fs::write(cache.join(file), b"x").unwrap();
        }
        fs::write(cache.join(".gitignore"), b"*\n").unwrap();
        fs::create_dir_all(cache_root(&app).join("start")).unwrap();
        fs::create_dir_all(cache.join("user-stuff")).unwrap();

        heal_legacy_layout(&app);

        for legacy in [
            "start",
            "start-bundle",
            "deps",
            "ab",
            "3f",
            "ssr-resolve.jsonl",
            "graph-snapshot.json",
        ] {
            assert!(!cache.join(legacy).exists(), "{legacy} must be removed");
        }
        assert!(cache.join(".gitignore").exists());
        assert!(cache_root(&app).join("start").exists());
        assert!(
            cache.join("user-stuff").exists(),
            "unknown dirs are left alone"
        );
    }

    fn shared_pair(label: &str) -> (PersistentCache, PersistentCache, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("oj-shared-cache-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = base.join("store/modules");
        let a = PersistentCache::new(base.join("wt-a/.oj-cache/v1"), "0.0.1-test")
            .with_shared(Some(shared.clone()));
        let b = PersistentCache::new(base.join("wt-b/.oj-cache/v1"), "0.0.1-test")
            .with_shared(Some(shared.clone()));
        (a, b, base)
    }

    #[test]
    fn relocatable_entries_are_shared_across_worktrees() {
        let (a, b, base) = shared_pair("hit");
        let module = CachedModule {
            code: "export const x = 1;".into(),
            fs_allow: vec!["ws:node_modules/dep".into()],
            ..Default::default()
        };
        let key = disk_key(&a, b"src", "/src/App.tsx", "dev");
        a.put(&key, &module);
        assert_eq!(
            b.get(&key).as_ref(),
            Some(&module),
            "worktree B reads what worktree A compiled"
        );
        // It lives in the shared directory, not in either app's cache.
        assert!(base
            .join("store/modules")
            .join(&key[..2])
            .join(format!("{key}.json"))
            .is_file());
        assert!(!base.join("wt-a/.oj-cache/v1").join(&key[..2]).exists());
    }

    #[test]
    fn pinned_entries_stay_in_their_own_worktree() {
        let (a, b, base) = shared_pair("pin");
        let pinned = CachedModule {
            code: "import u from \"/@fs//work/wt-a/pkg/u.ts\";".into(),
            imports: vec!["/@fs//work/wt-a/pkg/u.ts".into()],
            ..Default::default()
        };
        let key = disk_key(&a, b"src", "/src/uses-sibling.ts", "dev");
        a.put(&key, &pinned);
        assert_eq!(
            a.get(&key).as_ref(),
            Some(&pinned),
            "A still hits its own entry"
        );
        assert_eq!(
            b.get(&key),
            None,
            "B must never receive an entry that points into A's checkout"
        );
        assert!(!base.join("store/modules").join(&key[..2]).exists());
    }

    #[test]
    fn without_a_shared_dir_everything_stays_local() {
        let cache = temp_cache("no-shared");
        let module = sample();
        let key = disk_key(&cache, b"src", "/src/a.ts", "dev");
        cache.put(&key, &module);
        assert_eq!(cache.get(&key).as_ref(), Some(&module));
    }

    #[test]
    fn corrupt_shared_entry_is_removed_and_misses() {
        let (a, b, base) = shared_pair("corrupt");
        let key = disk_key(&a, b"src", "/src/App.tsx", "dev");
        let shard = base.join("store/modules").join(&key[..2]);
        std::fs::create_dir_all(&shard).unwrap();
        let path = shard.join(format!("{key}.json"));
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(b.get(&key), None);
        assert!(!path.exists(), "corrupt shared entry deleted on read");
        let _ = a;
    }

    #[test]
    fn relocatability_covers_require_map_and_pkg_bundle_urls() {
        let clean = CachedModule {
            code: "require(\"react\");".into(),
            require_map: vec![("react".into(), "/node_modules/react/index.js".into())],
            ..Default::default()
        };
        assert!(clean.is_relocatable());
        let fs_require = CachedModule {
            require_map: vec![("sib".into(), "/@fs//work/wt-a/sib/index.js".into())],
            ..clean.clone()
        };
        assert!(!fs_require.is_relocatable(), "/@fs require target pins");
        let pkg_import = CachedModule {
            imports: vec!["/@oj-pkg/6162".into()],
            ..clean.clone()
        };
        assert!(
            !pkg_import.is_relocatable(),
            "/@oj-pkg hex-encodes an absolute path"
        );
    }

    #[test]
    fn cached_module_relocates_metadata_and_rehomes_in_another_worktree() {
        let root_a = Path::new("/work/wt-a/mono/app");
        let ws_a = Path::new("/work/wt-a/mono");
        let root_b = Path::new("/elsewhere/wt-b/mono/app");
        let ws_b = Path::new("/elsewhere/wt-b/mono");
        let module = CachedModule {
            code: "export {}".into(),
            fs_allow: vec![
                "/work/wt-a/mono/app/node_modules/dep".into(),
                "/work/wt-a/mono/packages/common".into(),
                "/outside/sibling".into(),
            ],
            watch_files: vec!["/work/wt-a/mono/app/tailwind.config.js".into()],
            ..Default::default()
        };
        let stored = module.relocated_for_store(root_a, ws_a);
        assert_eq!(
            stored.fs_allow,
            vec![
                "ws:node_modules/dep".to_string(),
                "mono:packages/common".to_string(),
                "/outside/sibling".to_string()
            ],
            "root-relative, workspace-relative, and external forms"
        );
        assert_eq!(
            stored.watch_files,
            vec!["ws:tailwind.config.js".to_string()]
        );
        // Reading worktree B expands against ITS root and workspace.
        let rehomed = stored.rehomed(root_b, ws_b);
        assert_eq!(
            rehomed.fs_allow,
            vec![
                "/elsewhere/wt-b/mono/app/node_modules/dep".to_string(),
                "/elsewhere/wt-b/mono/packages/common".to_string(),
                "/outside/sibling".to_string()
            ]
        );
        assert_eq!(
            rehomed.watch_files,
            vec!["/elsewhere/wt-b/mono/app/tailwind.config.js".to_string()]
        );
        // The roundtrip in one worktree is the identity.
        assert_eq!(
            module
                .relocated_for_store(root_a, ws_a)
                .rehomed(root_a, ws_a),
            module
        );
    }

    #[test]
    fn trace_rows_relocate_rehome_and_gate_admission() {
        let root_a = Path::new("/wt-a/mono/app");
        let ws_a = Path::new("/wt-a/mono");
        let module = CachedModule {
            code: "export {}".into(),
            trace: vec![
                TraceRow {
                    id: "/wt-a/mono/app/extra.txt".into(),
                    digest: "d1".into(),
                },
                TraceRow {
                    id: "/wt-a/mono/packages/tokens.json".into(),
                    digest: "d2".into(),
                },
                TraceRow {
                    id: "/etc/hosts".into(),
                    digest: "d3".into(),
                },
            ],
            ..Default::default()
        };
        let stored = module.relocated_for_store(root_a, ws_a);
        assert_eq!(stored.trace[0].id, "ws:extra.txt");
        assert_eq!(stored.trace[1].id, "mono:packages/tokens.json");
        assert_eq!(stored.trace[2].id, "/etc/hosts");
        assert!(
            !stored.is_relocatable(),
            "a trace row outside the workspace pins the entry"
        );
        let in_ws = CachedModule {
            trace: stored.trace[..2].to_vec(),
            ..stored.clone()
        };
        assert!(in_ws.is_relocatable(), "ws:/mono: trace rows do not pin");
        // B rehomes against its own roots; digests travel untouched.
        let rehomed = in_ws.rehomed(Path::new("/b/mono/app"), Path::new("/b/mono"));
        assert_eq!(rehomed.trace[0].id, "/b/mono/app/extra.txt");
        assert_eq!(rehomed.trace[1].id, "/b/mono/packages/tokens.json");
        assert_eq!(rehomed.trace[1].digest, "d2");
    }

    #[test]
    fn glob_trace_rows_relocate_behind_their_tag() {
        let module = CachedModule {
            trace: vec![TraceRow {
                id: "glob:/wt-a/mono/app/globbed/*.ts".into(),
                digest: "d".into(),
            }],
            ..Default::default()
        };
        let stored =
            module.relocated_for_store(Path::new("/wt-a/mono/app"), Path::new("/wt-a/mono"));
        assert_eq!(stored.trace[0].id, "glob:ws:globbed/*.ts");
        assert!(stored.is_relocatable());
        let rehomed = stored.rehomed(Path::new("/b/app"), Path::new("/b"));
        assert_eq!(rehomed.trace[0].id, "glob:/b/app/globbed/*.ts");
        // Out-of-workspace glob pins.
        let pinned = CachedModule {
            trace: vec![TraceRow {
                id: "glob:/elsewhere/*.ts".into(),
                digest: "d".into(),
            }],
            ..Default::default()
        };
        assert!(!pinned
            .relocated_for_store(Path::new("/wt-a/app"), Path::new("/wt-a"))
            .is_relocatable());
    }

    #[test]
    fn relocatability_is_judged_on_the_stored_form() {
        let clean = CachedModule {
            code: "import x from \"/src/a.js\";".into(),
            imports: vec!["/src/a.js".into()],
            fs_allow: vec!["ws:node_modules/dep".into()],
            watch_files: vec![],
            ..Default::default()
        };
        assert!(clean.is_relocatable());

        let abs_allow = CachedModule {
            fs_allow: vec!["/work/wt-a/node_modules/dep".into()],
            ..clean.clone()
        };
        assert!(
            !abs_allow.is_relocatable(),
            "absolute fs_allow pins the entry"
        );

        let fs_import = CachedModule {
            imports: vec!["/@fs//work/wt-a/pkg/util.ts".into()],
            ..clean.clone()
        };
        assert!(!fs_import.is_relocatable(), "/@fs import pins the entry");

        let fs_in_code = CachedModule {
            code: "import u from \"/@fs//work/wt-a/pkg/util.ts\";".into(),
            ..clean.clone()
        };
        assert!(!fs_in_code.is_relocatable());

        // The workspace-relative /@fs/@mono form does NOT pin: the serving
        // worktree resolves it against its own workspace root.
        let mono_import = CachedModule {
            code: "import r from \"/@fs/@mono/node_modules/react/index.js?v=1\";".into(),
            imports: vec!["/@fs/@mono/node_modules/react/index.js?v=1".into()],
            fs_allow: vec!["mono:node_modules/react".into()],
            ..clean.clone()
        };
        assert!(
            mono_import.is_relocatable(),
            "@mono urls are worktree-independent"
        );
        // But one pinning occurrence among mono ones still pins.
        let mixed = CachedModule {
            code: "import a from \"/@fs/@mono/x.js\"; import b from \"/@fs//work/wt-a/y.js\";"
                .into(),
            ..clean.clone()
        };
        assert!(!mixed.is_relocatable(), "one absolute /@fs still pins");
    }

    #[test]
    fn cache_root_is_relocatable_and_stays_versioned() {
        let app = Path::new("/srv/app");
        let versioned = format!("v{CACHE_ROOT_VERSION}");

        let out = Some(Path::new("/out/oj"));
        assert_eq!(
            cache_root_in(app, None),
            app.join(".oj-cache").join(&versioned)
        );
        assert_eq!(
            cache_root_in(app, out),
            Path::new("/out/oj").join(&versioned)
        );
        // An empty value is not a directory; it must not put the cache at "/v1".
        assert_eq!(
            cache_root_in(app, Some(Path::new(""))),
            app.join(".oj-cache").join(&versioned)
        );
        // Whoever creates and marks the cache area has to land in the same
        // place, or a relocated cache still leaves a directory in the app.
        assert_eq!(cache_base_in(app, out), Path::new("/out/oj"));
        assert!(cache_root_in(app, out).starts_with(cache_base_in(app, out)));
    }

    // A disk key is a lowercase blake3 hex digest, the same for the same
    // inputs under the same salt, and distinct over a corpus of near inputs:
    // sources a byte apart, urls that are prefixes of one another, modes
    // that shift a character across the field boundary.
    #[test]
    fn disk_keys_are_digests_and_distinct_over_a_corpus_of_near_inputs() {
        let cache = temp_cache("corpus");
        let twin = PersistentCache::new(std::env::temp_dir().join("twin"), "0.0.1-test");
        let mut seen = std::collections::HashSet::new();
        let sources: Vec<Vec<u8>> = (0..8u8)
            .map(|i| {
                let mut s = b"export const x = 1;".to_vec();
                if i > 0 {
                    s.push(i);
                }
                s
            })
            .collect();
        let urls = [
            "/src/a.ts",
            "/src/a.tsx",
            "/src/a.ts?raw",
            "/src/a.ts?url",
            "/src/a",
            "/src/a/",
            "/src/aa.ts",
            "/@fs/@mono/src/a.ts",
            "/node_modules/a/index.js",
        ];
        let modes = [
            "dev",
            "dev@1",
            "dev@12",
            "dev@1+setcf",
            "dev+setcf",
            "server",
            "dev+deps01",
            "dev+deps0",
            "de",
            "dev+vms",
            "dev+esm",
            "dev+cjs",
        ];
        for source in &sources {
            for url in urls {
                for mode in modes {
                    let key = disk_key(&cache, source, url, mode);
                    assert_eq!(key.len(), 64);
                    assert!(is_lower_hex(&key), "{key}");
                    assert_eq!(
                        key,
                        disk_key(&twin, source, url, mode),
                        "same salt, same name"
                    );
                    assert!(seen.insert(key), "{url} {mode} collided");
                }
            }
        }
        // Mode and url meet at a NUL: a character shifted across it is
        // another key.
        assert_ne!(
            disk_key(&cache, b"s", "/x", "dev+a"),
            disk_key(&cache, b"s", "a/x", "dev+")
        );
        // Salt extras are fields in order: the same extras in another order
        // name another entry.
        let ab = PersistentCache::new(std::env::temp_dir(), "1")
            .with_salt_extra("a")
            .with_salt_extra("b");
        let ba = PersistentCache::new(std::env::temp_dir(), "1")
            .with_salt_extra("b")
            .with_salt_extra("a");
        assert_ne!(
            disk_key(&ab, b"s", "/x", "dev"),
            disk_key(&ba, b"s", "/x", "dev")
        );
    }

    // Relative identity follows path components, never string prefixes: a
    // sibling that shares the root's spelling is outside, a trailing
    // separator on the root is the same root, the root itself is the empty
    // key. A `..` is kept as spelled (`ws:../x` means the same place
    // relative to every root); a `.` is no component.
    #[test]
    fn rel_key_follows_components_not_string_prefixes() {
        use crate::store::rel_key;
        let root = Path::new("/work/app");
        assert_eq!(rel_key(root, Path::new("/work/app2/x.ts")), None);
        assert_eq!(rel_key(root, Path::new("/work/app.bak/x.ts")), None);
        assert_eq!(rel_key(root, Path::new("/work/ap/x.ts")), None);
        assert_eq!(rel_key(root, Path::new("work/app/x.ts")), None);
        assert_eq!(
            rel_key(Path::new("/work/app/"), Path::new("/work/app/x.ts")).as_deref(),
            Some("x.ts")
        );
        assert_eq!(rel_key(root, Path::new("/work/app/")).as_deref(), Some(""));
        assert_eq!(
            rel_key(root, Path::new("/work/app/a b/\u{fc}.ts")).as_deref(),
            Some("a b/\u{fc}.ts")
        );
        assert_eq!(
            rel_key(root, Path::new("/work/app/./x.ts")).as_deref(),
            Some("x.ts")
        );
        assert_eq!(
            rel_key(root, Path::new("/work/app/../x.ts")).as_deref(),
            Some("../x.ts")
        );
    }
}

#[cfg(test)]
mod store_stress_tests {
    //! The shared store is written by every oj on the machine at once and
    //! read by servers that trust it: these pin what must hold under races,
    //! torn files and entries another process put there.
    use super::*;

    fn base(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("oj-store-stress-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn worktree(base: &Path, name: &str) -> PersistentCache {
        PersistentCache::new(base.join(name).join(".oj-cache/v1"), "0.0.1-test")
            .with_shared(Some(base.join("store/modules")))
    }

    fn module(code: &str) -> CachedModule {
        CachedModule {
            code: code.to_string(),
            kind: "esm".into(),
            ..Default::default()
        }
    }

    fn files_in_shard(base: &Path, key: &str) -> Vec<String> {
        std::fs::read_dir(base.join("store/modules").join(&key[..2]))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    // Many threads of one process, and two worktrees' caches on one shared
    // directory, write one key at once while readers poll it: a reader sees
    // nothing or one whole entry some writer wrote, and the shard ends with
    // the one file and no temp file.
    #[test]
    fn racing_writers_of_one_key_leave_one_whole_entry() {
        let base = base("race");
        let a = worktree(&base, "wt-a");
        let b = worktree(&base, "wt-b");
        let key = a.disk_key(&module_key(&source_hash(b"src"), "/src/App.tsx", "dev"));
        assert_eq!(
            key,
            b.disk_key(&module_key(&source_hash(b"src"), "/src/App.tsx", "dev"))
        );
        let bodies: Vec<String> = (0..64)
            .map(|i| format!("export const x = {i}; // {}", "x".repeat(2000 + i)))
            .collect();
        let torn = std::sync::atomic::AtomicUsize::new(0);
        let reads = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for (i, body) in bodies.iter().enumerate() {
                let cache = if i % 2 == 0 { &a } else { &b };
                let key = &key;
                s.spawn(move || {
                    for _ in 0..8 {
                        cache.put(key, &module(body));
                    }
                });
            }
            for reader in [&a, &b] {
                let (key, bodies, torn, reads) = (&key, &bodies, &torn, &reads);
                s.spawn(move || {
                    for _ in 0..400 {
                        if let Some(seen) = reader.get(key) {
                            reads.fetch_add(1, Ordering::Relaxed);
                            if !bodies.contains(&seen.code) {
                                torn.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        std::thread::yield_now();
                    }
                });
            }
        });
        assert_eq!(torn.into_inner(), 0, "a reader saw bytes no writer wrote");
        assert!(reads.into_inner() > 0, "the readers never saw an entry");
        let last = a.get(&key).expect("an entry survives");
        assert!(bodies.contains(&last.code));
        let files = files_in_shard(&base, &key);
        assert_eq!(files, vec![format!("{key}.json")], "{files:?}");
    }

    // A crash mid-write of another oj (one that wrote in place rather than
    // via a temp file): a valid prefix of a real entry is a corrupt entry,
    // removed on read and never served.
    #[test]
    fn a_torn_entry_is_removed_and_misses() {
        let base = base("torn");
        let a = worktree(&base, "wt-a");
        let key = a.disk_key(&module_key(&source_hash(b"src"), "/src/a.ts", "dev"));
        a.put(&key, &module("export const whole = 1;"));
        let path = base
            .join("store/modules")
            .join(&key[..2])
            .join(format!("{key}.json"));
        let bytes = std::fs::read(&path).unwrap();
        for cut in [1, bytes.len() / 3, bytes.len() - 1] {
            std::fs::write(&path, &bytes[..cut]).unwrap();
            assert_eq!(a.get(&key), None, "a prefix of {cut} bytes served");
            assert!(!path.exists(), "the torn file stays after a cut at {cut}");
        }
    }

    // An entry in the shared directory that names a checkout (put there by
    // another oj version, or a copied store) is poison for every other
    // worktree: a read refuses it and removes it, whatever wrote it.
    #[test]
    fn a_shared_entry_that_pins_a_checkout_is_refused_on_read() {
        let base = base("poison");
        let a = worktree(&base, "wt-a");
        let key = a.disk_key(&module_key(&source_hash(b"src"), "/src/a.ts", "dev"));
        let shard = base.join("store/modules").join(&key[..2]);
        std::fs::create_dir_all(&shard).unwrap();
        let path = shard.join(format!("{key}.json"));
        let poison = CachedModule {
            imports: vec!["/@fs//work/wt-zzz/pkg/u.ts".into()],
            ..module("import u from \"/@fs//work/wt-zzz/pkg/u.ts\";")
        };
        std::fs::write(&path, serde_json::to_vec(&poison).unwrap()).unwrap();
        assert_eq!(a.get(&key), None, "a pinned shared entry was served");
        assert!(!path.exists(), "the poison stays in the store");
        // The same entry in the worktree's own cache is its own business.
        a.put(&key, &poison);
        assert_eq!(a.get(&key).as_ref(), Some(&poison));
        assert!(!path.exists(), "a pinned put never lands in the shared dir");
    }

    // Every path shape under the root relocates to `ws:` and comes back
    // whole; anything outside stays as it was and keeps the entry local.
    #[test]
    fn relocation_round_trips_every_path_shape_and_admits_only_path_free_entries() {
        let root = Path::new("/work/wt-a/mono/app");
        let ws = Path::new("/work/wt-a/mono");
        let other_root = Path::new("/elsewhere/b/mono/app");
        let other_ws = Path::new("/elsewhere/b/mono");
        let under_root = [
            "src/App.tsx",
            "src/deep/er/path/x.ts",
            "node_modules/dep/index.js",
            "with space/ü.ts",
            ".oj-cache/v1/x.json",
            "src/App.tsx?import&t=5",
        ];
        let under_ws = ["node_modules/react/index.js", "packages/ui/Button.tsx"];
        let outside = [
            "/opt/other/x.ts",
            "/work/wt-a/mono2/x.ts",
            "/work/wt-a/monoapp/x.ts",
        ];
        let mut seed = 7u64;
        let mut pick = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..500 {
            let mut fs_allow = Vec::new();
            let mut watch = Vec::new();
            let mut trace = Vec::new();
            let mut has_outside = false;
            for _ in 0..pick(4) + 1 {
                let (entry, out) = match pick(3) {
                    0 => (root.join(under_root[pick(under_root.len())]), false),
                    1 => (ws.join(under_ws[pick(under_ws.len())]), false),
                    _ => (PathBuf::from(outside[pick(outside.len())]), true),
                };
                has_outside |= out;
                let entry = entry.to_string_lossy().into_owned();
                match pick(3) {
                    0 => fs_allow.push(entry),
                    1 => watch.push(entry),
                    _ => trace.push(TraceRow {
                        id: entry,
                        digest: "d".into(),
                    }),
                }
            }
            let module = CachedModule {
                code: "export {}".into(),
                fs_allow,
                watch_files: watch,
                trace,
                ..Default::default()
            };
            let stored = module.relocated_for_store(root, ws);
            assert_eq!(
                stored.is_relocatable(),
                !has_outside,
                "admission for {module:?}"
            );
            assert_eq!(stored.rehomed(root, ws), module, "round trip");
            if !has_outside {
                let moved = stored.rehomed(other_root, other_ws);
                for entry in moved.fs_allow.iter().chain(&moved.watch_files) {
                    assert!(
                        entry.starts_with("/elsewhere/b/mono"),
                        "{entry} did not move with the worktree"
                    );
                }
                assert_eq!(
                    moved.relocated_for_store(other_root, other_ws),
                    stored,
                    "the stored form is the same from either worktree"
                );
            }
        }
    }
}

#[cfg(all(test, unix))]
mod store_permission_tests {
    //! A shared store another user owns, or a read-only mount: sharing is
    //! lost, the app's own cache is not, and nothing panics.
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn an_unwritable_shared_dir_keeps_entries_local() {
        // Root writes anywhere; the test means nothing there.
        if unsafe { libc_geteuid() } == 0 {
            return;
        }
        let base = std::env::temp_dir().join(format!("oj-store-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = base.join("store/modules");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o555)).unwrap();
        let cache = PersistentCache::new(base.join("wt-a/.oj-cache/v1"), "0.0.1-test")
            .with_shared(Some(shared.clone()));
        let key = cache.disk_key(&module_key(&source_hash(b"src"), "/src/a.ts", "dev"));
        let module = CachedModule {
            code: "export const x = 1;".into(),
            ..Default::default()
        };
        cache.put(&key, &module);
        let got = cache.get(&key);
        let shared_has = shared.join(&key[..2]).exists();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!shared_has, "written into a read-only store");
        assert_eq!(got.as_ref(), Some(&module), "the app's own cache took it");
    }

    extern "C" {
        #[link_name = "geteuid"]
        fn libc_geteuid() -> u32;
    }
}

#[cfg(test)]
mod store_removal_tests {
    use super::*;

    // The store directory disappears under a running server (a cache clean,
    // a sandbox reset): reads miss, the next write recreates it, nothing
    // panics.
    #[test]
    fn a_shared_dir_removed_underneath_is_recreated_by_the_next_write() {
        let base = std::env::temp_dir().join(format!("oj-store-removed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = base.join("store/modules");
        let cache = PersistentCache::new(base.join("wt-a/.oj-cache/v1"), "0.0.1-test")
            .with_shared(Some(shared.clone()));
        let module = CachedModule {
            code: "export const x = 1;".into(),
            ..Default::default()
        };
        let key = cache.disk_key(&module_key(&source_hash(b"src"), "/src/a.ts", "dev"));
        cache.put(&key, &module);
        assert_eq!(cache.get(&key).as_ref(), Some(&module));
        std::fs::remove_dir_all(base.join("store")).unwrap();
        assert_eq!(cache.get(&key), None, "a removed store misses");
        let other = cache.disk_key(&module_key(&source_hash(b"src"), "/src/b.ts", "dev"));
        cache.put(&other, &module);
        assert_eq!(cache.get(&other).as_ref(), Some(&module));
        assert!(shared.is_dir(), "the write recreated the store");
    }
}
