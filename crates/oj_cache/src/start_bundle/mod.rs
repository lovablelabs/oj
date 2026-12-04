// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The Start client-bundle store: generations keyed by the module closure,
//! chunk bytes deduplicated in a content-addressed blob store, a `current`
//! pointer, and pinning so a served bundle survives later eviction.
//!
//! Generations and blobs live in the shared oj store when there is one, so
//! worktree B restores the bundle worktree A built: closure keys and stored
//! closures are root-relative (`ws:<rel>`), and so are the stored globs.
//! `current` and the memo stay per-root; each process mirrors its root's
//! `current` into `pins/`, which every store's eviction honors while the
//! process lives and keeps refreshing it.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::integrity::{self, ExpectedFile, VerifyMode};

mod epoch;
mod memo;
mod persist;
mod prune;

use epoch::epoch;
pub use memo::MEMO_FRESHNESS_SLACK_NS;
use memo::{build_memo, read_memo, verified_digests, write_memo, Digests};

pub const START_BUNDLE_FORMAT: u32 = 6;
pub const DEFAULT_PRUNE_BUDGET_BYTES: u64 = 1024 * 1024 * 1024;
/// Generations kept per store, enforced on every persist. Vite's dep cache
/// keeps exactly one generation; this store keeps `current` plus a small
/// recency window so reverting to a just-seen closure restores warm, while a
/// long editing session cannot accumulate one generation per save.
pub const KEEP_GENERATIONS: usize = 8;
/// The shared store serves every worktree and app on the machine, so its
/// generation window is wider than a single app's. Either window counts
/// the generations of one salt (one app, mode, tool version and config),
/// so one app's churn never evicts another's; the boot-time budget prune
/// bounds the directory as a whole.
pub const SHARED_KEEP_GENERATIONS: usize = 32;
/// Cold-worktree probe: with no per-root `current`, try this many of the most
/// recently used shared generations' closures as key predictions.
const PROBE_CANDIDATES: usize = 4;

/// glob-scopes.json is the generation's `import.meta.glob` calls, which a
/// restore re-expands (see [`StartBundleStore::restore`]).
/// client-modules.json is the chunk each module is in, which answers a
/// page's `import()` of a restored hot bundle while nothing has been edited.
const ARTIFACTS: [&str; 4] = [
    "client-entry.modules",
    "manifest.ts",
    GLOB_SCOPES_FILE,
    "client-modules.json",
];
const GLOB_SCOPES_FILE: &str = "glob-scopes.json";
const CLOSURE_FILE: &str = "closure.json";
const MEMO_FILE: &str = "memo.json";
const MANIFEST_FILE: &str = "manifest.json";
const CURRENT_FILE: &str = "current";
/// Pin files inside the shared dir: `pins/<hash(root)>-<boot>-<pid>-<session>`
/// names the generation a running process at that root serves, so one
/// worktree's eviction can never delete blobs another running server reads
/// live (see [`pin_id_for`]).
const PINS_DIR: &str = "pins";
/// A pin whose file has not been refreshed for this long belongs to a
/// process that is gone (deleted checkout, abandoned sandbox, a crash on a
/// machine that has since rebooted): eviction may ignore it, and the next
/// scan removes the pin file itself. A running server refreshes its pin
/// well inside this ([`StartBundleStore::refresh_pin`], every ten minutes),
/// and a pin of a process this boot knows to be dead is dropped sooner.
pub const PIN_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// How often a long-lived server should call [`StartBundleStore::refresh_pin`].
pub const PIN_REFRESH_EVERY: Duration = Duration::from_secs(10 * 60);
/// What an in-root glob pattern's root prefix is stored as.
const GLOB_ROOT_TOKEN: &str = "\0ws/";
const LEGACY_POINTER_FILE: &str = "latest";
const TOUCH_FILE: &str = "last-used";
const BLOBS_DIR: &str = "blobs";
const CHUNKS_DIR: &str = "client-chunks";
const CHUNK_INDEX_FILE: &str = "client-chunks.json";
const CSS_URLS_FILE: &str = "css-urls.json";

pub struct StartBundleStore {
    /// The canonical root: closure ids relativize against it.
    root: PathBuf,
    /// The root as the caller spells it, which the bundle's glob patterns use.
    root_spelled: PathBuf,
    /// Per-root pointer state: `current` and `memo.json`. Never shared.
    local: PathBuf,
    /// This root's pin file name in the shared dir (hash of the canonical root).
    pin_id: String,
    keep_generations: usize,
    /// Generation entries and blobs (the shared store's, when there is one).
    dir: PathBuf,
    salt: String,
    verify: VerifyMode,
    /// The newest detached eviction thread. Each new sweep first joins its
    /// predecessor (inside the thread, so the save path never waits), which
    /// serializes sweeps; joining this handle therefore joins them all.
    sweeper: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PinnedBundle {
    pub entry: String,
    chunks: HashMap<String, PinnedChunk>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PinnedChunk {
    pub path: PathBuf,
    pub size: u64,
    pub hash: Option<String>,
}

impl PinnedBundle {
    /// A bundle from its entry's name and its chunks by name (the store pins
    /// one from a generation's manifest; this is for a bundle assembled
    /// elsewhere, tests included).
    pub fn new(entry: String, chunks: impl IntoIterator<Item = (String, PinnedChunk)>) -> Self {
        Self {
            entry,
            chunks: chunks.into_iter().collect(),
        }
    }

    pub fn chunk(&self, name: &str) -> Option<&PinnedChunk> {
        self.chunks
            .get(name)
            .or_else(|| (name == "client-entry.js").then(|| self.chunks.get(&self.entry))?)
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Whether `name` is the entry chunk (also served as `client-entry.js`).
    pub fn is_entry(&self, name: &str) -> bool {
        name == self.entry || name == "client-entry.js"
    }

    /// Every chunk by name, in no particular order.
    pub fn chunks(&self) -> impl Iterator<Item = (&str, &PinnedChunk)> {
        self.chunks
            .iter()
            .map(|(name, chunk)| (name.as_str(), chunk))
    }

    /// The content hash of each chunk that has one.
    pub fn hashes(&self) -> impl Iterator<Item = &str> {
        self.chunks.values().filter_map(|c| c.hash.as_deref())
    }

    /// Whether any chunk of this bundle has content hash `hash`.
    pub fn has_hash(&self, hash: &str) -> bool {
        self.chunks
            .values()
            .any(|c| c.hash.as_deref() == Some(hash))
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// No chunks: what start dev serves while the client bundle has never
    /// built (its boot bundle failed), until an edit bundles it.
    pub fn empty() -> Self {
        Self {
            entry: String::new(),
            chunks: HashMap::new(),
        }
    }

    pub fn from_build_dir(start_dir: &Path) -> Option<Self> {
        let index = read_chunk_index(start_dir)?;
        let chunk_dir = start_dir.join(CHUNKS_DIR);
        let mut chunks = HashMap::with_capacity(index.files.len());
        for f in index.files {
            let path = chunk_dir.join(&f.name);
            let size = fs::metadata(&path).ok()?.len();
            chunks.insert(
                f.name,
                PinnedChunk {
                    path,
                    size,
                    hash: None,
                },
            );
        }
        Some(Self {
            entry: index.entry,
            chunks,
        })
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct GenerationManifest {
    format: u32,
    /// The store salt this generation was keyed under (see
    /// [`StartBundleStore::salt_id`]): the cold probe tries only the
    /// generations a key of this store could name.
    #[serde(default)]
    salt_id: String,
    entry: String,
    css_urls: Vec<String>,
    files: BTreeMap<String, ManifestFile>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct ManifestFile {
    hash: String,
    size: u64,
}

#[derive(Deserialize)]
struct ChunkIndex {
    entry: String,
    files: Vec<ChunkIndexFile>,
}

#[derive(Deserialize)]
struct ChunkIndexFile {
    name: String,
    #[allow(dead_code)]
    size: u64,
}

#[derive(Debug, PartialEq)]
pub struct RestoreStats {
    pub key: String,
    pub files: usize,
    pub chunks: usize,
    pub rehashed: usize,
    pub elapsed_ms: u128,
    /// The sources the restored bundle stands for, as the key was verified.
    pub inputs: Vec<RestoredInput>,
}

/// A closure file as a restore verified it: its size and mtime (ns) when
/// usable, the blake3 digest of its bytes, and whether that stat vouches for
/// them (false with no stat, or one within the freshness slack). The digest
/// tells a file rewritten with the same bytes from a saved one.
#[derive(Clone, Debug, PartialEq)]
pub struct RestoredInput {
    pub file: PathBuf,
    pub stat: Option<(u64, u64)>,
    pub digest: [u8; 32],
    pub settled: bool,
}

#[derive(Debug, PartialEq)]
pub enum Miss {
    NoPreviousBuild,
    ClosureUnreadable,
    ClosureFileUnreadable(PathBuf),
    NoEntryForKey(String),
    EntryCorrupt(String),
    ChunkCorrupt {
        key: String,
        name: String,
        detail: String,
    },
    ArtifactWriteFailed(String),
    GlobGrew(PathBuf),
}

impl std::fmt::Display for Miss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn short(key: &str) -> &str {
            key.get(..8).unwrap_or(key)
        }
        match self {
            Miss::NoPreviousBuild => write!(f, "no previous build"),
            Miss::ClosureUnreadable => write!(f, "previous closure unreadable"),
            Miss::ClosureFileUnreadable(p) => {
                write!(f, "closure file unreadable: {}", p.display())
            }
            Miss::NoEntryForKey(k) => write!(f, "no cached bundle for key {}…", short(k)),
            Miss::EntryCorrupt(k) => write!(f, "cached entry {}… corrupt, removed", short(k)),
            Miss::ChunkCorrupt { key, name, detail } => write!(
                f,
                "chunk {name} of entry {}… failed verification ({detail}); entry removed",
                short(key)
            ),
            Miss::ArtifactWriteFailed(name) => {
                write!(f, "could not write restored artifact {name}")
            }
            Miss::GlobGrew(p) => {
                write!(f, "{} is new to a bundled glob", p.display())
            }
        }
    }
}

impl StartBundleStore {
    pub fn new(root: &Path, tool_version: &str, verify: VerifyMode) -> Self {
        Self::for_mode(root, tool_version, verify, "development")
    }

    /// A store keyed by the dev mode too: `.env.<mode>` feeds the client bundle's
    /// import.meta.env, so `oj dev --mode staging` must not restore a bundle
    /// built for `development` (or the other way round).
    pub fn for_mode(root: &Path, tool_version: &str, verify: VerifyMode, mode: &str) -> Self {
        let local = crate::cache_root(root).join("start-bundle");
        let (dir, keep) = match crate::store::store_root() {
            Some(store) => (store.join("start-bundle"), SHARED_KEEP_GENERATIONS),
            None => (local.clone(), KEEP_GENERATIONS),
        };
        Self::at_dirs(root, dir, local, keep, tool_version, verify, mode)
    }

    /// The explicit layout `for_mode` resolves into: generation entries and
    /// blobs at `dir` (shareable), `current` and the memo at `local`
    /// (per-root). Tests and embedders that must not touch the user's shared
    /// store build through this.
    pub fn at_dirs(
        root: &Path,
        dir: PathBuf,
        local: PathBuf,
        keep_generations: usize,
        tool_version: &str,
        verify: VerifyMode,
        mode: &str,
    ) -> Self {
        // Canonical, so rolldown's realpath ids and macOS /var symlink
        // spellings both relativize.
        let root_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let pin_id = pin_id_for(&root_canon, process_pin_session());
        Self {
            root: root_canon,
            root_spelled: root.to_path_buf(),
            local,
            pin_id,
            keep_generations,
            dir,
            salt: format!(
                "{tool_version}:{START_BUNDLE_FORMAT}:start-bundle:{mode}:{}",
                epoch(root, mode)
            ),
            verify,
            sweeper: std::sync::Mutex::new(None),
        }
    }

    /// This store pinning under `session` instead of the process's own id:
    /// what a second server at this root in another process would hold.
    /// Tests stand two sandboxes up in one process with it.
    pub fn pin_session(mut self, session: &str) -> Self {
        self.pin_id = pin_id_for(&self.root, session);
        self
    }

    /// Rewrites this process's pin for the generation it serves (the root's
    /// `current`), so a server that has not persisted or restored for a
    /// while still holds its blobs past [`PIN_MAX_AGE`]. Two small file
    /// writes, nothing read but `current`; a long-lived server calls it
    /// every [`PIN_REFRESH_EVERY`].
    pub fn refresh_pin(&self) {
        if let Some(key) = read_current(&self.local) {
            self.write_current(&key);
        }
    }

    /// Removes this process's pin: on a clean shutdown the generation it
    /// served is a plain generation again, evictable at once rather than
    /// after [`PIN_MAX_AGE`]. The root's `current` stays, so the next boot
    /// at this root restores it when it still holds.
    pub fn release_pin(&self) {
        let _ = fs::remove_file(self.dir.join(PINS_DIR).join(&self.pin_id));
    }

    /// This store with the contents of `files` in its key: inputs of the
    /// bundle that no closure lists (a missing one keys as missing). A
    /// generation built from other contents is then no restore's match. The
    /// files are named by their closure id (root-relative under the root),
    /// so two worktrees with the same inputs key the same.
    pub fn keyed_by_files(mut self, files: &[PathBuf]) -> Self {
        let mut hasher = blake3::Hasher::new();
        for file in files {
            hasher.update(self.closure_id(file).as_bytes());
            match fs::read(file) {
                Ok(bytes) => {
                    hasher.update(&[1]);
                    hasher.update(&(bytes.len() as u64).to_le_bytes());
                    hasher.update(&bytes);
                }
                Err(_) => {
                    hasher.update(&[0]);
                }
            }
        }
        self.salt.push_str(":inputs:");
        self.salt.push_str(&hasher.finalize().to_hex());
        self
    }

    /// This store with `value` in its key, named `label`: an input of the
    /// bundle that is no file (the env its code inlines).
    pub fn keyed_by(mut self, label: &str, value: &str) -> Self {
        let digest = blake3::hash(value.as_bytes());
        self.salt.push(':');
        self.salt.push_str(label);
        self.salt.push(':');
        self.salt.push_str(&digest.to_hex());
        self
    }

    /// Keeps `bytes` as `name` with the generation `key`: state a caller
    /// derives from that bundle (the StyleX rules its modules compiled to)
    /// travels with it to every worktree that restores it. False when there
    /// is no such generation (or `name` is not a plain file name).
    pub fn attach(&self, key: &str, name: &str, bytes: &[u8]) -> bool {
        self.attachment_path(key, name)
            .is_some_and(|path| integrity::atomic_write(&path, bytes).is_ok())
    }

    /// What [`Self::attach`] kept as `name` with the generation `key`.
    pub fn attachment(&self, key: &str, name: &str) -> Option<Vec<u8>> {
        fs::read(self.attachment_path(key, name)?).ok()
    }

    fn attachment_path(&self, key: &str, name: &str) -> Option<PathBuf> {
        let plain = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                && !s.starts_with('.')
        };
        let entry = self.dir.join(key);
        (plain(key) && plain(name) && entry.is_dir()).then(|| entry.join(format!("attach-{name}")))
    }

    /// Folds `extra` into the key salt: bundle inputs only the caller knows.
    /// Hash them worktree-independently, or nothing is shared.
    pub fn with_extra_salt(mut self, extra: &[u8]) -> Self {
        self.salt.push(':');
        self.salt.push_str(&blake3::hash(extra).to_hex());
        self
    }

    /// The generation `current` names, when its closure still hashes to a
    /// stored key. The key covers every file the bundle read, but a file an
    /// `import.meta.glob` would expand to now and the bundle never read (one
    /// added while no server watched) is in no closure: `glob_members` maps
    /// the generation's glob-scopes.json (rehomed onto this root) to the
    /// files its calls expand to today, and any one outside the closure is a
    /// miss, as Vite expands every glob anew on each start.
    ///
    /// A cold worktree has no `current`, so the most recently used shared
    /// generations stand in as predictions: their closures are root-relative,
    /// so this worktree's own files decide whether one holds.
    pub fn restore(
        &self,
        start_dir: &Path,
        glob_members: impl Fn(&str) -> Vec<PathBuf>,
    ) -> Result<(RestoreStats, PinnedBundle), Miss> {
        let started = Instant::now();
        let predictions: Vec<(String, bool)> = match read_current(&self.local) {
            Some(current) => vec![(current, true)],
            None => self
                .recent_generation_keys(PROBE_CANDIDATES)
                .into_iter()
                .map(|k| (k, false))
                .collect(),
        };
        let mut last = Miss::NoPreviousBuild;
        for (candidate, own) in predictions {
            match self.restore_candidate(start_dir, &candidate, own, &glob_members) {
                Ok((key, files, digests, manifest)) => {
                    // Always rewritten: the pin file's freshness is what
                    // protects this generation's blobs from another
                    // worktree's eviction.
                    self.write_current(&key);
                    let stats = RestoreStats {
                        key,
                        files: files.len(),
                        chunks: manifest.files.len(),
                        rehashed: digests.rehashed,
                        elapsed_ms: started.elapsed().as_millis(),
                        inputs: digests.inputs(&files),
                    };
                    return Ok((stats, self.pin(&manifest)));
                }
                Err(miss) if own => return Err(miss),
                Err(miss) => last = miss,
            }
        }
        Err(last)
    }

    /// One prediction: the generation `candidate`'s closure, rehomed and
    /// hashed here, must name a stored entry.
    fn restore_candidate(
        &self,
        start_dir: &Path,
        candidate: &str,
        own: bool,
        glob_members: &impl Fn(&str) -> Vec<PathBuf>,
    ) -> Result<(String, Vec<PathBuf>, Digests, GenerationManifest), Miss> {
        let candidate_dir = self.dir.join(candidate);
        let Some((ids, files)) = self.read_closure_rehomed(&candidate_dir.join(CLOSURE_FILE))
        else {
            // Only this root's own generation is known broken; a probed one
            // may just be from a store another oj writes.
            if own {
                let _ = fs::remove_dir_all(&candidate_dir);
            }
            return Err(Miss::ClosureUnreadable);
        };
        let stored_globs = fs::read_to_string(candidate_dir.join(GLOB_SCOPES_FILE))
            .unwrap_or_else(|_| "[]".into());
        let globs = self.rehome_globs(&stored_globs);
        let read: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
        if let Some(added) = glob_members(&globs).into_iter().find(|f| {
            !read.contains(f.as_path())
                && fs::canonicalize(f).map_or(true, |real| !read.contains(real.as_path()))
        }) {
            return Err(Miss::GlobGrew(added));
        }
        let memo = read_memo(&self.local);
        let digests = verified_digests(&files, &ids, memo.as_ref());
        let key = self.key_from(&files, &ids, &digests.hashes, globs_pin_root(&stored_globs))?;
        let entry = self.dir.join(&key);
        if !entry.is_dir() {
            return Err(Miss::NoEntryForKey(key));
        }
        let Some(manifest) = read_manifest(&entry) else {
            let _ = fs::remove_dir_all(&entry);
            return Err(Miss::EntryCorrupt(key));
        };
        if let Err((name, detail)) = self.verify_members(&manifest) {
            let _ = fs::remove_dir_all(&entry);
            return Err(Miss::ChunkCorrupt { key, name, detail });
        }
        restore_artifacts(&entry, start_dir, &manifest, &key, &globs)?;
        restore_build_view(start_dir, &manifest, &files)
            .map_err(|_| Miss::ArtifactWriteFailed(CHUNK_INDEX_FILE.to_string()))?;
        if digests.rehashed > 0 || !self.local.join(MEMO_FILE).is_file() {
            write_memo(&self.local, &build_memo(&ids, &digests));
        }
        touch(&entry);
        Ok((key, files, digests, manifest))
    }

    fn pin(&self, manifest: &GenerationManifest) -> PinnedBundle {
        let blobs = self.dir.join(BLOBS_DIR);
        let chunks = manifest
            .files
            .iter()
            .map(|(name, f)| {
                (
                    name.clone(),
                    PinnedChunk {
                        path: blobs.join(&f.hash),
                        size: f.size,
                        hash: Some(f.hash.clone()),
                    },
                )
            })
            .collect();
        PinnedBundle {
            entry: manifest.entry.clone(),
            chunks,
        }
    }

    fn verify_members(&self, manifest: &GenerationManifest) -> Result<(), (String, String)> {
        let blobs = self.dir.join(BLOBS_DIR);
        let items: Vec<(String, PathBuf, ExpectedFile)> = manifest
            .files
            .iter()
            .map(|(name, f)| {
                (
                    name.clone(),
                    blobs.join(&f.hash),
                    ExpectedFile {
                        size: f.size,
                        hash: f.hash.clone(),
                    },
                )
            })
            .collect();
        let mode = self.verify;
        let results = par_map(&items, |(name, path, expected)| {
            Some(match integrity::verify_file(path, expected, mode) {
                Ok(()) => Ok(()),
                Err(e) => {
                    if !matches!(e, integrity::VerifyError::Io(_)) {
                        let _ = fs::remove_file(path);
                    }
                    Err((name.clone(), e.to_string()))
                }
            })
        });
        for r in results.into_iter().flatten() {
            r?;
        }
        Ok(())
    }

    /// The closure's hash under the store salt. Files key by their
    /// worktree-independent id, so two worktrees with the same content
    /// compute one key; `pin_root` (a generation whose globs reach outside
    /// the root) mixes the root in, keeping that generation to this root.
    fn key_from(
        &self,
        files: &[PathBuf],
        ids: &[String],
        digests: &[Option<blake3::Hash>],
        pin_root: bool,
    ) -> Result<String, Miss> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.salt.as_bytes());
        if pin_root {
            hasher.update(b"\0root=");
            hasher.update(self.root.as_os_str().as_encoded_bytes());
        }
        for ((path, id), digest) in files.iter().zip(ids).zip(digests) {
            let Some(digest) = digest else {
                return Err(Miss::ClosureFileUnreadable(path.clone()));
            };
            hasher.update(&[0]);
            hasher.update(id.as_bytes());
            hasher.update(&[0]);
            hasher.update(digest.as_bytes());
        }
        Ok(hasher.finalize().to_hex().to_string())
    }

    /// The worktree-independent identity of a closure file: `ws:<rel>` under
    /// the (canonical) root, the canonical absolute path otherwise. It keys
    /// the bundle hash, the stored closure and the memo alike.
    fn closure_id(&self, path: &Path) -> String {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        match crate::store::rel_key(&self.root, &canon) {
            Some(rel) => format!("ws:{rel}"),
            None => canon.to_string_lossy().into_owned(),
        }
    }

    /// A stored closure, rehomed against this root: the ids stay the
    /// identity, the paths are where this checkout reads the bytes.
    fn read_closure_rehomed(&self, path: &Path) -> Option<(Vec<String>, Vec<PathBuf>)> {
        let bytes = fs::read(path).ok()?;
        let mut ids: Vec<String> = serde_json::from_slice(&bytes).ok()?;
        if ids.is_empty() {
            return None;
        }
        ids.sort();
        ids.dedup();
        let files = ids
            .iter()
            .map(|id| match id.strip_prefix("ws:") {
                Some(rel) => self.root.join(rel),
                None => PathBuf::from(id),
            })
            .collect();
        Some((ids, files))
    }

    /// glob-scopes.json as stored: every pattern's root prefix (either
    /// spelling) becomes [`GLOB_ROOT_TOKEN`].
    fn relocate_globs(&self, json: &str) -> String {
        let roots: Vec<String> = [&self.root_spelled, &self.root]
            .iter()
            .map(|r| format!("{}/", r.display()))
            .collect();
        map_glob_strings(json, |s| {
            let (neg, body) = s.strip_prefix('!').map_or(("", s), |b| ("!", b));
            match roots.iter().find_map(|r| body.strip_prefix(r.as_str())) {
                Some(rest) => format!("{neg}{GLOB_ROOT_TOKEN}{rest}"),
                None => s.to_string(),
            }
        })
    }

    /// A stored glob-scopes.json with this root put back in.
    fn rehome_globs(&self, json: &str) -> String {
        let root = format!("{}/", self.root_spelled.display());
        map_glob_strings(json, |s| s.replacen(GLOB_ROOT_TOKEN, &root, 1))
    }

    fn write_current(&self, key: &str) {
        let _ = fs::create_dir_all(&self.local);
        let _ = integrity::atomic_write(&self.local.join(CURRENT_FILE), key.as_bytes());
        // The pin mirrors `current` into the shared dir, where every store's
        // eviction sees it; rewritten, not touched, so its mtime is its
        // freshness.
        let pins = self.dir.join(PINS_DIR);
        let _ = fs::create_dir_all(&pins);
        let _ = integrity::atomic_write(&pins.join(&self.pin_id), key.as_bytes());
    }

    /// Generation keys eviction must not remove: this root's `current` plus
    /// every pin still held (see [`Self::held_pins`]).
    fn protected_keys(&self) -> HashSet<String> {
        let mut keys: HashSet<String> = read_current(&self.local).into_iter().collect();
        keys.extend(self.held_pins().into_iter().map(|pin| pin.key));
        keys
    }

    /// Whether a held pin of another process names `key`: that process
    /// serves the generation from its blobs right now.
    fn pinned_by_another_root(&self, key: &str) -> bool {
        self.held_pins()
            .iter()
            .any(|pin| pin.name != self.pin_id && pin.key == key)
    }

    /// One pass over the pins dir: the pins still held, each with the key it
    /// names. A pin older than [`PIN_MAX_AGE`], or whose name says its
    /// process is gone ([`pin_holder_is_dead`]), is deleted instead of
    /// honored, so a fleet of short-lived processes leaves no pile behind
    /// and the budget stays enforceable. Only this process's own pin is
    /// never deleted here.
    fn held_pins(&self) -> Vec<HeldPin> {
        let mut pins = Vec::new();
        let Ok(entries) = fs::read_dir(self.dir.join(PINS_DIR)) else {
            return pins;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_some_and(|age| age > PIN_MAX_AGE);
            if name != self.pin_id && (stale || pin_holder_is_dead(&name)) {
                let _ = fs::remove_file(e.path());
            } else if let Ok(key) = fs::read_to_string(e.path()) {
                pins.push(HeldPin {
                    name,
                    key: key.trim().to_string(),
                });
            }
        }
        pins
    }

    /// A short digest of this store's salt, what every key of this store
    /// hashes under: a generation of another app, mode, tool version or
    /// config (the shared dir holds them all) is told apart by it before
    /// its closure is hashed.
    fn salt_id(&self) -> String {
        blake3::hash(self.salt.as_bytes()).to_hex()[..16].to_string()
    }

    /// The most recently used generations under this store's salt, newest
    /// first, for the cold probe. One under another salt can never match a
    /// key of this store, and would only take a candidate's place.
    fn recent_generation_keys(&self, cap: usize) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let salt_id = self.salt_id();
        let mut gens: Vec<(SystemTime, String)> = entries
            .flatten()
            .filter(is_generation_dir)
            .map(|e| {
                (
                    prune::generation_stamp(&e.path()),
                    e.file_name().to_string_lossy().into_owned(),
                )
            })
            .collect();
        gens.sort_by_key(|(stamp, _)| std::cmp::Reverse(*stamp));
        gens.into_iter()
            .map(|(_, k)| k)
            .filter(|k| read_manifest(&self.dir.join(k)).is_some_and(|m| m.salt_id == salt_id))
            .take(cap)
            .collect()
    }
}

/// A pin as a scan found it: its file name and the generation it names.
struct HeldPin {
    name: String,
    key: String,
}

/// The pin file name of `root` under `session`:
/// `<hash(root)>-<boot>-<pid>-<session>`. The root's hash, so pins of one
/// checkout sort together; the boot and the pid, so a scan can tell a pin
/// whose process is gone (see [`pin_holder_is_dead`]) without waiting for
/// it to age out; and the session, so two processes at the same path
/// (sandboxes run their app at one path over one store) never share a pin.
/// Sharing one, the second process's pin named only its own generation and
/// the first's lost its protection, and eviction swept the blobs from under
/// a running server.
fn pin_id_for(root: &Path, session: &str) -> String {
    let root = &blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex()[..16];
    format!("{root}-{}-{}-{session}", boot_token(), std::process::id())
}

/// What a pid means on this machine right now: the kernel's boot id and
/// this process's pid namespace (Linux), joined without hyphens. A pid is
/// only comparable to the pids a scan can see when both match; across a
/// reboot or a container boundary the same number is another process. "0"
/// where neither is readable, which no real token equals.
fn boot_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| {
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().replace('-', ""))
            .unwrap_or_default();
        let pid_ns = fs::read_link("/proc/self/ns/pid")
            .map(|l| {
                l.to_string_lossy()
                    .chars()
                    .filter(char::is_ascii_digit)
                    .collect::<String>()
            })
            .unwrap_or_default();
        if boot.is_empty() || pid_ns.is_empty() {
            "0".to_string()
        } else {
            format!("{boot}{pid_ns}")
        }
    })
}

/// Whether a pin's name says its process is gone: the pin is from this
/// boot and pid namespace, so its pid is one of ours to look up, and
/// `/proc/<pid>` is not there. A pin from another boot or namespace, of an
/// older layout, or on a platform without `/proc` cannot be told, and is
/// honored until it ages out.
fn pin_holder_is_dead(name: &str) -> bool {
    let mut parts = name.splitn(4, '-');
    let (Some(_root), Some(boot), Some(pid), Some(_session)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if boot == "0" || boot != boot_token() {
        return false;
    }
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    pid != std::process::id() && !Path::new("/proc").join(pid.to_string()).exists()
}

/// This process's pin session: random, made once. Every store of this
/// process (one per persist) rewrites the same pin file, so a process leaves
/// one pin behind, which the next scan drops once the process is gone (or
/// after [`PIN_MAX_AGE`] when that cannot be told).
fn process_pin_session() -> &'static str {
    static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SESSION.get_or_init(integrity::random_tag)
}

/// A generation dir: anything in the store dir but the blob store, the pins
/// and `.tmp-` staging.
fn is_generation_dir(e: &fs::DirEntry) -> bool {
    let name = e.file_name();
    let name = name.to_string_lossy();
    name != BLOBS_DIR && name != PINS_DIR && !name.starts_with(".tmp-") && e.path().is_dir()
}

/// Whether stored globs still name an absolute path (a pattern outside the
/// root), which pins the generation to the root that built it.
fn globs_pin_root(stored: &str) -> bool {
    let mut absolute = false;
    map_glob_strings(stored, |s| {
        absolute |= s.trim_start_matches('!').starts_with('/');
        s.to_string()
    });
    absolute
}

/// glob-scopes.json with every string inside `patterns` mapped. Anything
/// unparseable passes through as is (the restore treats it as no globs).
fn map_glob_strings(json: &str, mut f: impl FnMut(&str) -> String) -> String {
    let Ok(mut calls) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return json.to_string();
    };
    for call in &mut calls {
        if let Some(patterns) = call.get_mut("patterns").and_then(|p| p.as_array_mut()) {
            for p in patterns {
                if let Some(s) = p.as_str() {
                    *p = serde_json::Value::String(f(s));
                }
            }
        }
    }
    serde_json::to_string(&calls).unwrap_or_else(|_| json.to_string())
}

/// Copies the generation's artifacts and css urls into the build dir. A
/// missing artifact means the entry is corrupt and it is removed.
fn restore_artifacts(
    entry: &Path,
    start_dir: &Path,
    manifest: &GenerationManifest,
    key: &str,
    globs: &str,
) -> Result<(), Miss> {
    // The closure list is written by `restore_build_view`, rehomed onto this
    // root; the stored globs come rehomed too.
    for name in ARTIFACTS {
        let bytes = match name {
            GLOB_SCOPES_FILE => Ok(globs.as_bytes().to_vec()),
            _ => fs::read(entry.join(name)),
        };
        let Ok(bytes) = bytes else {
            let _ = fs::remove_dir_all(entry);
            return Err(Miss::EntryCorrupt(key.to_string()));
        };
        if integrity::atomic_write(&start_dir.join(name), &bytes).is_err() {
            return Err(Miss::ArtifactWriteFailed(name.to_string()));
        }
    }
    let css = serde_json::to_vec(&manifest.css_urls).unwrap_or_else(|_| b"[]".to_vec());
    if integrity::atomic_write(&start_dir.join(CSS_URLS_FILE), &css).is_err() {
        return Err(Miss::ArtifactWriteFailed(CSS_URLS_FILE.to_string()));
    }
    Ok(())
}

/// The small files a fresh bundle leaves in the build dir besides the
/// artifacts: the chunk index and the closure, rehomed onto this root. A
/// restore from the shared store lands in a build dir that never built, so
/// without them the dev rebundle gate has no closure to consult. The chunks
/// themselves stay in the blob store, served from there (no per-boot copy
/// of the chunk set; see [`StartBundleStore::restore`]).
fn restore_build_view(
    start_dir: &Path,
    manifest: &GenerationManifest,
    files: &[PathBuf],
) -> std::io::Result<()> {
    let index: Vec<serde_json::Value> = manifest
        .files
        .iter()
        .map(|(name, f)| serde_json::json!({ "name": name, "size": f.size }))
        .collect();
    let index = serde_json::json!({ "entry": manifest.entry, "files": index });
    integrity::atomic_write(
        &start_dir.join(CHUNK_INDEX_FILE),
        index.to_string().as_bytes(),
    )?;
    let closure: Vec<String> = files
        .iter()
        .map(|f| f.to_string_lossy().into_owned())
        .collect();
    integrity::atomic_write(
        &start_dir.join(CLOSURE_FILE),
        &serde_json::to_vec(&closure).unwrap_or_default(),
    )
}

/// The trimmed generation key `current` points at.
fn read_current(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(CURRENT_FILE))
        .ok()
        .map(|s| s.trim().to_string())
}

fn read_closure(path: &Path) -> Option<Vec<PathBuf>> {
    let bytes = fs::read(path).ok()?;
    let files: Vec<String> = serde_json::from_slice(&bytes).ok()?;
    if files.is_empty() {
        return None;
    }
    let mut files: Vec<PathBuf> = files.into_iter().map(PathBuf::from).collect();
    files.sort();
    files.dedup();
    Some(files)
}

fn read_manifest(entry: &Path) -> Option<GenerationManifest> {
    let bytes = fs::read(entry.join(MANIFEST_FILE)).ok()?;
    let manifest: GenerationManifest = serde_json::from_slice(&bytes).ok()?;
    if manifest.format != START_BUNDLE_FORMAT || manifest.files.is_empty() {
        return None;
    }
    Some(manifest)
}

fn read_chunk_index(start_dir: &Path) -> Option<ChunkIndex> {
    let bytes = fs::read(start_dir.join(CHUNK_INDEX_FILE)).ok()?;
    let index: ChunkIndex = serde_json::from_slice(&bytes).ok()?;
    if index.files.is_empty() {
        return None;
    }
    Some(index)
}

fn read_css_urls(start_dir: &Path) -> Vec<String> {
    fs::read(start_dir.join(CSS_URLS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn hash_file(p: &Path) -> Option<blake3::Hash> {
    fs::read(p).ok().map(|bytes| blake3::hash(&bytes))
}

fn mtime_ns(meta: &fs::Metadata) -> Option<u64> {
    let t = meta.modified().ok()?;
    u64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

fn par_map<I: Sync, T: Send>(items: &[I], f: impl Fn(&I) -> Option<T> + Sync) -> Vec<Option<T>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len().max(1));
    if threads <= 1 {
        return items.iter().map(&f).collect();
    }
    let chunk = items.len().div_ceil(threads);
    let mut out: Vec<Option<T>> = Vec::new();
    out.resize_with(items.len(), || None);
    std::thread::scope(|s| {
        for (part, slots) in items.chunks(chunk).zip(out.chunks_mut(chunk)) {
            let f = &f;
            s.spawn(move || {
                for (p, slot) in part.iter().zip(slots) {
                    *slot = f(p);
                }
            });
        }
    });
    out
}

/// Stamps the entry as used now. Written aside and renamed over, never
/// opened in place: in a shared store a symlink planted at the touch file
/// would otherwise be followed and its target truncated.
fn touch(entry: &Path) {
    let _ = integrity::atomic_write(&entry.join(TOUCH_FILE), b"");
}

fn entry_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

#[cfg(test)]
mod tests;
