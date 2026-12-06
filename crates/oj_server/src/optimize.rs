// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

/// The `optimizeDeps` knobs that apply to DIRECTLY-SERVED deps (ones the
/// optimizer did not pre-bundle): `exclude` routes a dep through plugin
/// hooks like Vite, and `needsInterop` forces the CJS interop rewrite even
/// when static analysis reads the dep as ESM.
pub struct OptimizeView {
    pub exclude: std::collections::HashSet<String>,
    pub needs_interop: std::collections::HashSet<String>,
}

impl OptimizeView {
    pub fn new(exclude: Vec<String>, needs_interop: Vec<String>) -> Self {
        OptimizeView {
            exclude: exclude.into_iter().collect(),
            needs_interop: needs_interop.into_iter().collect(),
        }
    }

    fn names(&self, set: &std::collections::HashSet<String>, path: &std::path::Path) -> bool {
        package_name(path).is_some_and(|name| set.contains(&name))
    }

    pub fn is_excluded(&self, path: &std::path::Path) -> bool {
        self.names(&self.exclude, path)
    }

    pub fn needs_forced_interop(&self, path: &std::path::Path) -> bool {
        self.names(&self.needs_interop, path)
    }
}

/// The npm package name a node_modules path belongs to (`@scope/name` or `name`).
pub(crate) fn package_name(entry: &std::path::Path) -> Option<String> {
    let comps: Vec<&std::ffi::OsStr> = entry.components().map(|c| c.as_os_str()).collect();
    let idx = comps.iter().rposition(|c| *c == "node_modules")?;
    let first = comps.get(idx + 1)?.to_str()?;
    if first.starts_with('@') {
        Some(format!("{first}/{}", comps.get(idx + 2)?.to_str()?))
    } else {
        Some(first.to_string())
    }
}

#[derive(Clone)]
pub struct DepMeta {
    pub file: String,
    pub needs_interop: bool,
    /// Importer rewrite target `/@oj-deps/<file>?v=<version>`; the version query
    /// is what lets the response be served immutable (Vite's ensureVersionQuery).
    pub url: String,
    /// Vite's fileHash: the served file and its entry chunk's imports (a
    /// named-export facade's bundle's), not its code. A re-optimization whose
    /// previously served entries all hash the same commits without a reload.
    /// Empty for a provisional (registered, not yet bundled) entry.
    pub file_hash: String,
}

/// The `?v=` a meta's URL carries.
fn url_version(url: &str) -> &str {
    url.rsplit_once("?v=").map(|(_, v)| v).unwrap_or("")
}

/// The bundle file a bare dep is going to have: known at registration, like
/// Vite's `getOptimizedDepPath`, so the import rewrites to it before any
/// bundling.
fn flatten_dep_file(dep: &str) -> String {
    format!("{}.mjs", crate::prebundle::entry_name(dep))
}

pub type DepMap = HashMap<String, DepMeta>;

pub struct OptimizedDeps {
    rx: watch::Receiver<Option<Arc<DepMap>>>,
    dir: PathBuf,
    /// The session's base version: the persisted one on a warm boot, else
    /// the prebundle hash, salted per process when there is no ledger (see
    /// [`DepLedger`]). Empty when disabled.
    version: String,
    rerun: Option<Arc<RerunState>>,
    link_memo: LinkMemo,
}

/// Commit callback: the newly optimized deps, empty when a batch failed.
type OnCommit = Box<dyn Fn(&[String]) + Send + Sync>;

/// Vite's discovered-deps machinery: a bare import the serve-time rewrite
/// finds missing from the pre-bundle registers here (`registerMissingImport`)
/// and is rewritten to its FUTURE optimized URL at once; the dep route holds
/// requests for a pending bundle until the debounced rerun commits. A commit
/// that changed previously served entries (by `fileHash`) bumps the browser
/// version everywhere and reloads; one that did not keeps every served URL
/// valid and reloads nothing, exactly Vite's needsReload split.
struct RerunState {
    /// Base prebundle hash, the seed of every browser version.
    hash: String,
    /// Salts every version this optimizer mints: a per-process timestamp,
    /// Vite's sessionTimestamp, when there is no ledger; empty with one, so
    /// every store that bundled one plan mints the same URLs (the ledger
    /// keeps a URL from naming two bundles, see [`DepLedger`]).
    epoch: String,
    /// What each URL already served; `None` leaves the epoch alone to keep
    /// URLs unique.
    ledger: Option<DepLedger>,
    tx: watch::Sender<Option<Arc<DepMap>>>,
    /// Every serve-time-discovered dep with its provisional meta (the version
    /// its URLs were first served under); persists across reruns.
    discovered: std::sync::Mutex<std::collections::BTreeMap<String, DepMeta>>,
    /// Discovered deps whose rerun has not committed yet: the dep route
    /// blocks on these (Vite awaits the processing promise).
    pending: std::sync::Mutex<std::collections::HashSet<String>>,
    wake: tokio::sync::mpsc::UnboundedSender<()>,
    browser_version: std::sync::RwLock<String>,
    /// Deps a rerun could not bundle (or whose rerun failed): registration
    /// declines them, so their importers keep the per-file path instead of a
    /// phantom optimized URL. Vite instead resets `discovered` and retries on
    /// the next request, which can loop a persistently failing dep.
    failed: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Set when the initial pre-bundle failed outright: registration declines
    /// everything, so every dep keeps the per-file path, instead of phantom
    /// optimized URLs and a failed rerun per batch.
    dead: std::sync::atomic::AtomicBool,
    exclude: Vec<String>,
    discovery: bool,
    on_commit: std::sync::OnceLock<OnCommit>,
    /// The dev server's static-import crawl, done once it flips true; the
    /// initial commit holds for it (see [`hold_for_crawl_end`]).
    crawl_end: std::sync::OnceLock<watch::Receiver<bool>>,
}

/// What the dep route should do once `await_dep` settles.
pub enum DepServe {
    Ready,
    /// The request's `?v=` predates the committed pre-bundle (Vite's
    /// ERR_OUTDATED_OPTIMIZED_DEP): answer 504, the page is mid-reload.
    Outdated,
}

/// A discovery's URL version: the base key, the optimizer's epoch, and the
/// (sorted) discovered set, so chunks that change can never be served under a
/// URL a page already holds (Vite's getDiscoveredBrowserHash). URLs are
/// `immutable`, and a later session (a restart, a cleared cache) may bundle
/// other bytes under the same set: the epoch, or with a ledger its records,
/// keep any URL from ever naming two bundles.
fn browser_hash<'a>(
    hash: &str,
    epoch: &str,
    discovered: impl Iterator<Item = &'a String>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(hash.as_bytes());
    hasher.update(b"\0");
    hasher.update(epoch.as_bytes());
    for dep in discovered {
        hasher.update(b"\0");
        hasher.update(dep.as_bytes());
    }
    hasher.finalize().to_hex()[..8].to_string()
}

/// Vite's sessionTimestamp, taken once per optimizer.
fn session_timestamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_default()
}

/// Which bytes every dep URL has served, so versions can be content-derived
/// instead of per session. Vite salts every version with a per-process
/// sessionTimestamp because its URLs are cached `immutable`: a restart that
/// rebundled other bytes under an old URL would leave browsers on the old
/// ones. That also makes every worktree mint its own URLs, and the dep
/// version salts every persistent module-cache key, so no two worktrees
/// could ever share a compiled module. The ledger gives the same guarantee
/// without the per-process salt: versions come from the inputs alone (the
/// prebundle hash and the dependency names, as Vite's committed
/// browserHash), so every store that bundled one plan mints one URL and the
/// compiles keyed on it are one entry everywhere (a fresh sandbox's keys
/// agree with a substituter's); each URL is recorded write-once with its
/// file's content hash, and a commit whose bytes disagree with a recorded
/// URL re-mints a version from the bytes (and reloads, as a contradicted
/// plan does).
struct DepLedger {
    dir: PathBuf,
    /// The pre-bundle directory: the bytes a URL serves are its file's.
    deps: PathBuf,
}

impl DepLedger {
    /// The ledger under `dir`, the shared oj store's, so worktrees share
    /// URLs. `None` when it cannot be written.
    fn open(dir: PathBuf, deps: PathBuf) -> Option<Self> {
        std::fs::create_dir_all(&dir).ok()?;
        // Writable, or there is no ledger (a per-process epoch then).
        let probe = dir.join(format!("probe-{}", oj_cache::integrity::temp_tag()));
        std::fs::write(&probe, b"").ok()?;
        let _ = std::fs::remove_file(&probe);
        Some(Self { dir, deps })
    }

    /// The store's ledger for an app's `deps` dir. Without the store there
    /// is no ledger: a session mints its own versions (Vite's
    /// sessionTimestamp) and never re-reads a bundle to vouch for its bytes.
    fn in_store(deps: &Path) -> Option<Self> {
        Self::open(
            oj_cache::store::store_root()?.join("dep-ledger"),
            deps.to_path_buf(),
        )
    }

    /// The hash of the bytes `meta`'s URL serves, its bundled file's. Vite's
    /// `fileHash` (the entry's name and imports) is not one: an edited
    /// dependency bundles to other bytes under the same name. `None` for a
    /// file not written yet (a provisional entry, a failed run).
    fn bytes_hash(&self, meta: &DepMeta) -> Option<String> {
        let bytes = std::fs::read(self.deps.join(&meta.file)).ok()?;
        Some(blake3::hash(&bytes).to_hex().to_string())
    }

    /// Records that `/@oj-deps/<file>?v=<version>` serves bytes hashing to
    /// `file_hash`, or checks that it already did.
    fn agrees(&self, version: &str, file: &str, file_hash: &str) -> bool {
        let dir = self.dir.join(version);
        if std::fs::create_dir_all(&dir).is_err() {
            return false;
        }
        let path = dir.join(&blake3::hash(file.as_bytes()).to_hex()[..16]);
        write_once(&path, file_hash.as_bytes())
            && std::fs::read(&path).is_ok_and(|b| b == file_hash.as_bytes())
    }
}

/// Creates `path` holding `bytes` unless it exists: written aside and hard
/// linked into place, so a reader never sees a partial file and the first
/// writer wins. False only when neither this write nor an earlier one landed.
/// The aside file is created new under a name with a per-process counter
/// and a random part (`integrity::temp_tag`): two threads of one process
/// never share it, and nothing else that can write the shared store can
/// plant a symlink at it to be written through.
fn write_once(path: &Path, bytes: &[u8]) -> bool {
    if path.is_file() {
        return true;
    }
    let tmp = path.with_extension(format!("tmp-{}", oj_cache::integrity::temp_tag()));
    let linked = oj_cache::integrity::write_new(&tmp, bytes).is_ok()
        && match std::fs::hard_link(&tmp, path) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::AlreadyExists,
        };
    let _ = std::fs::remove_file(&tmp);
    linked
}

/// Whether the ledger agrees with every bundled entry of `map` under the
/// version its URL carries (provisional entries have no bytes yet).
fn ledger_agrees(rerun: &RerunState, map: &DepMap) -> bool {
    let Some(ledger) = &rerun.ledger else {
        return true;
    };
    map.values()
        .filter(|meta| !meta.file_hash.is_empty())
        .all(|meta| {
            let version = url_version(&meta.url);
            let Some(bytes) = ledger.bytes_hash(meta) else {
                return true;
            };
            version.is_empty() || ledger.agrees(version, &meta.file, &bytes)
        })
}

/// Moves every URL of `map` to a version derived from its bytes that the
/// ledger agrees with: two worktrees that hit the same disagreement re-mint
/// the same version. A ledger that never agrees (unwritable) falls back to a
/// per-process version, unique by construction.
fn remint(rerun: &RerunState, base: &str, map: &mut DepMap) -> String {
    let bytes: std::collections::BTreeSet<String> = map
        .iter()
        .map(|(dep, meta)| {
            let hash = rerun
                .ledger
                .as_ref()
                .and_then(|l| l.bytes_hash(meta))
                .unwrap_or_else(|| meta.file_hash.clone());
            format!("{dep}\0{hash}")
        })
        .collect();
    let restamp = |map: &mut DepMap, version: &str| {
        for meta in map.values_mut() {
            meta.url = dep_url(&meta.file, version);
        }
    };
    for attempt in 0..4 {
        let version = browser_hash(
            &format!("{base}+bytes{attempt}"),
            &rerun.epoch,
            bytes.iter(),
        );
        restamp(map, &version);
        if ledger_agrees(rerun, map) {
            return version;
        }
    }
    let version = browser_hash(
        &format!("{base}+session"),
        &session_timestamp(),
        bytes.iter(),
    );
    restamp(map, &version);
    version
}

/// Vite's `moduleListContains`: an exclude entry names the dep or a parent path.
fn module_list_contains(list: &[String], dep: &str) -> bool {
    list.iter()
        .any(|m| m == dep || dep.starts_with(&format!("{m}/")))
}

/// `/@oj-deps/<file>?v=<version>` (Vite: `<cacheDir>/deps/<file>?v=<browserHash>`).
pub fn dep_url(file: &str, version: &str) -> String {
    if version.is_empty() {
        format!("/@oj-deps/{file}")
    } else {
        format!("/@oj-deps/{file}?v={version}")
    }
}

/// The URL prefix Vite serves its optimized deps under, from the resolved
/// `cacheDir` (createIsOptimizedDepUrl): `<cacheDir>/deps` as a path under
/// the root, `/node_modules/.vite/deps/` by default, or `/@fs/<absolute>/
/// deps/` when the cache dir is outside the root (a root inside a package,
/// whose manifest above it places the cache). A dep's URL is
/// `<prefix><flattenId(dep)>.js?v=<browserHash>`.
pub fn vite_deps_url_prefix(root: &Path, cache_dir: &Path) -> String {
    let deps = cache_dir.join("deps");
    match deps.strip_prefix(root) {
        Ok(rel) => format!("/{}/", rel.display()),
        Err(_) => format!("/@fs{}/", deps.display()),
    }
}

/// Vite's `flattenId` (utils.ts), the file stem its optimizer gives a dep:
/// `react-dom/client` is `react-dom_client`, `@tanstack/react-query` is
/// `@tanstack_react-query`, `lodash.merge` is `lodash__merge`. A literal
/// underscore run gains two more before the other replacements, a nested
/// `a > b` id joins on `_n_`, and a character the file system would refuse
/// becomes `_0<hex>_`. Vite hashes a stem past 170 characters; such an id is
/// left long here, as no dep in practice reaches it.
pub fn vite_flat_id(dep: &str) -> String {
    let mut out = String::with_capacity(dep.len() + 8);
    let mut chars = dep.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '_' => {
                out.push(c);
                while chars.peek() == Some(&'_') {
                    out.push(chars.next().unwrap());
                }
                out.push_str("__");
            }
            '/' => out.push('_'),
            '.' => out.push_str("__"),
            '>' => {
                while out.ends_with(char::is_whitespace) {
                    out.pop();
                }
                while chars.peek().is_some_and(|n| n.is_whitespace()) {
                    chars.next();
                }
                out.push_str("_n_");
            }
            '\u{0}'..='\u{1f}'
            | '"'
            | '#'
            | '$'
            | '%'
            | '&'
            | '*'
            | '+'
            | ','
            | ':'
            | ';'
            | '<'
            | '='
            | '?'
            | '['
            | ']'
            | '^'
            | '`'
            | '{'
            | '|'
            | '}'
            | '\u{7f}' => {
                out.push_str(&format!("_0{:x}_", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// The dep ids a Vite flat stem can stand for, the likeliest first: the
/// flattening is not one to one (`lodash___es` is `lodash_es`, `lodash/.es`
/// or `lodash./es`), so each spend of an underscore run on `/`, `.` or a
/// literal run is tried, kept when it flattens back to the stem and reads as
/// a specifier (no empty or dot-led path segment). The caller resolves the
/// candidates in order; the installed one wins, and a nested (`_n_`) or
/// escaped (`_0xx_`) stem's readings resolve to nothing.
pub fn vite_flat_candidates(flat: &str) -> Vec<String> {
    fn expand(rest: &str, prefix: String, out: &mut Vec<String>) {
        if out.len() >= 64 {
            return;
        }
        if rest.is_empty() {
            out.push(prefix);
            return;
        }
        if !rest.starts_with('_') {
            let end = rest.find('_').unwrap_or(rest.len());
            return expand(&rest[end..], prefix + &rest[..end], out);
        }
        let run = rest.len() - rest.trim_start_matches('_').len();
        for take in 1..=run {
            let piece = match take {
                1 => "/".to_string(),
                2 => ".".to_string(),
                k => "_".repeat(k - 2),
            };
            expand(&rest[take..], format!("{prefix}{piece}"), out);
        }
    }
    let mut out = Vec::new();
    expand(flat, String::new(), &mut out);
    out.retain(|dep| {
        vite_flat_id(dep) == flat
            && dep
                .split('/')
                .all(|seg| !seg.is_empty() && !seg.starts_with('.'))
    });
    out
}

/// Rolldown links a chunk to an entry chunk as `./<entry>.mjs`, which the
/// browser resolves without the `?v=` the app's imports of that entry carry:
/// two URLs, so the entry evaluates twice. Each such import moves to the
/// entry's own URL, as Vite's resolve plugin gives a relative import of an
/// optimized file that file's browserHash. `None` when nothing links.
///
/// The answer stays valid under a `?v=` URL's immutable caching: a file can
/// only name entries of its own bundle (`[name].mjs`; chunks carry a hash),
/// a no-reload commit keeps every committed entry's version and bytes, and a
/// reload commit moves every URL, the referencing file's included.
///
/// Chunk imports stay bare, a deliberate divergence: Vite versions those too
/// (its metadata.chunks carry a browserHash), but a hashed chunk name only
/// ever has one URL form, so there is no second instance to prevent and the
/// hash already busts caches.
fn linked_entry_edits(
    map: &DepMap,
    name: &str,
    code: &[u8],
) -> Option<oj_compiler::SpecifierEdits> {
    let text = std::str::from_utf8(code).ok()?;
    let entries: HashMap<&str, &str> = map
        .values()
        .filter(|meta| !url_version(&meta.url).is_empty())
        .filter_map(|meta| Some((meta.file.as_str(), meta.url.strip_prefix("/@oj-deps/")?)))
        .collect();
    if !mentions_entry(text, &entries) {
        return None;
    }
    oj_compiler::specifier_edits(text, Path::new(name), |spec| {
        entries
            .get(spec.strip_prefix("./")?)
            .map(|url| format!("./{url}"))
    })
}

/// [`linked_entry_edits`] applied: the unmemoized one-shot form (tests).
#[cfg(test)]
fn linked_entry_imports(map: &DepMap, name: &str, code: &[u8]) -> Option<String> {
    let edits = linked_entry_edits(map, name, code)?;
    Some(edits.apply(std::str::from_utf8(code).ok()?))
}

/// The parse-free gate before linking: whether a quoted `./<entry>` appears
/// at all, which most pre-bundle files never do.
fn mentions_entry(text: &str, entries: &HashMap<&str, &str>) -> bool {
    let bytes = text.as_bytes();
    text.match_indices("./").any(|(at, _)| {
        let Some(&quote @ (b'"' | b'\'')) = at.checked_sub(1).and_then(|q| bytes.get(q)) else {
            return false;
        };
        text[at + 2..]
            .split(quote as char)
            .next()
            .is_some_and(|file| entries.contains_key(file))
    })
}

/// Memoized entry linking: the OXC parse runs once per commit instead of per
/// request. What is retained is the parse's OUTPUT — the specifier edit list,
/// ~a hundred bytes per file — never the rewritten bytes, so the memo's
/// resident size is negligible however many dep files a generation serves; a
/// hit re-splices the edits onto the freshly read bytes, a linear copy the
/// request already pays for the read. The generation is a digest of the
/// map's (file, url) pairs — an Arc address is not an identity (a freed
/// map's address can be reused) and a stale hit would poison an
/// immutable-cached URL. A new generation drops the previous one's entries
/// whole, and the source hash keeps a hit's spans sound across the window
/// where a rerun has written new bytes but not yet committed its map (the
/// reload bounds that window; Vite shares the exposure).
#[derive(Default)]
struct LinkMemo(Mutex<LinkMemoState>);

#[derive(Default)]
struct LinkMemoState {
    generation: Option<blake3::Hash>,
    files: HashMap<String, LinkedFile>,
}

struct LinkedFile {
    src_hash: blake3::Hash,
    /// `None`: the file links no entry and serves raw.
    edits: Option<Arc<oj_compiler::SpecifierEdits>>,
}

impl LinkMemo {
    fn link(&self, map: &DepMap, name: &str, code: Vec<u8>) -> Vec<u8> {
        let generation = entries_digest(map);
        let src_hash = blake3::hash(&code);
        {
            let mut state = self.0.lock().unwrap();
            if state.generation != Some(generation) {
                state.generation = Some(generation);
                state.files.clear();
            } else if let Some(file) = state.files.get(name) {
                if file.src_hash == src_hash {
                    return match &file.edits {
                        // The hash gate makes the spans valid: these are the
                        // bytes the memoized parse saw.
                        Some(edits) => splice(edits, code),
                        None => code,
                    };
                }
            }
        }
        // Parsed outside the lock: two racing first requests do the work
        // twice, every later one hits.
        let edits = linked_entry_edits(map, name, &code).map(Arc::new);
        let out = match &edits {
            Some(edits) => splice(edits, code),
            None => code,
        };
        let mut state = self.0.lock().unwrap();
        if state.generation == Some(generation) {
            state
                .files
                .insert(name.to_string(), LinkedFile { src_hash, edits });
        }
        out
    }
}

/// `edits.apply` over bytes already known to be the parse's exact utf8 input.
fn splice(edits: &oj_compiler::SpecifierEdits, code: Vec<u8>) -> Vec<u8> {
    match std::str::from_utf8(&code) {
        Ok(text) => edits.apply(text).into_bytes(),
        Err(_) => code,
    }
}

/// The memo's commit identity: (file, url) pairs, sorted (DepMap iteration
/// order is unstable), so any commit that moves a URL changes it.
fn entries_digest(map: &DepMap) -> blake3::Hash {
    let mut pairs: Vec<(&str, &str)> = map
        .values()
        .map(|meta| (meta.file.as_str(), meta.url.as_str()))
        .collect();
    pairs.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for (file, url) in pairs {
        hasher.update(file.as_bytes());
        hasher.update(&[0]);
        hasher.update(url.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize()
}

impl OptimizedDeps {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub async fn ready(&self) -> Arc<DepMap> {
        let mut rx = self.rx.clone();
        loop {
            if let Some(map) = rx.borrow().clone() {
                return map;
            }
            if rx.changed().await.is_err() {
                return Arc::new(DepMap::new());
            }
        }
    }

    /// Whether the first dependency scan is still running: no planned or
    /// committed map yet (Vite's pending `scanProcessing`).
    pub fn scan_pending(&self) -> bool {
        self.rerun.is_some() && self.rx.borrow().is_none()
    }

    pub fn disabled() -> Self {
        let (_tx, rx) = watch::channel(Some(Arc::new(DepMap::new())));
        OptimizedDeps {
            rx,
            dir: PathBuf::new(),
            version: String::new(),
            rerun: None,
            link_memo: LinkMemo::default(),
        }
    }

    /// The version the served URLs (and compile keys) carry right now: the
    /// base hash until a rerun commits, then the discovered-set hash.
    pub fn browser_version(&self) -> String {
        match &self.rerun {
            Some(r) => r.browser_version.read().unwrap().clone(),
            None => self.version.clone(),
        }
    }

    /// After a rerun commits: `&[String]` is the newly optimized deps. The
    /// caller invalidates its module caches and reloads the page here.
    pub fn set_on_commit(&self, f: OnCommit) {
        if let Some(r) = &self.rerun {
            let _ = r.on_commit.set(f);
        }
    }

    /// The dev server's crawl signal (true once every static import of the
    /// entries compiled). Without one the initial commit never holds.
    pub fn set_crawl_end(&self, crawl_done: watch::Receiver<bool>) {
        if let Some(r) = &self.rerun {
            let _ = r.crawl_end.set(crawl_done);
        }
    }

    /// Cheap pre-gate for the serve-time rewrite: whether `dep` could register
    /// at all, checked before the resolve and CJS-sniff work a registration
    /// needs.
    pub fn may_register(&self, dep: &str) -> bool {
        self.rerun.as_ref().is_some_and(|r| {
            r.discovery
                && !r.dead.load(std::sync::atomic::Ordering::Acquire)
                && !module_list_contains(&r.exclude, dep)
                && !r.failed.lock().unwrap().contains(dep)
        })
    }

    /// Each pre-bundled entry's file name with the URL importers name it by
    /// right now (its version moves with every rerun); chunks are absent.
    pub fn entry_urls(&self) -> HashMap<String, String> {
        self.rx
            .borrow()
            .as_ref()
            .map(|map| {
                map.values()
                    .filter(|meta| !url_version(&meta.url).is_empty())
                    .map(|meta| (meta.file.clone(), meta.url.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The live map's entry whose bundle is `file`.
    pub fn entry_by_file(&self, file: &str) -> Option<DepMeta> {
        let map = self.rx.borrow();
        map.as_ref()?
            .values()
            .find(|meta| meta.file == file)
            .cloned()
    }

    /// The dep (id and entry) `pred` picks, from the live map, else from the
    /// deps registered since and not bundled yet: how a request that names a
    /// dep other than by its id (Vite's flat file stem) finds it.
    pub fn find_dep(&self, pred: impl Fn(&str) -> bool) -> Option<(String, DepMeta)> {
        if let Some(found) = self
            .rx
            .borrow()
            .as_ref()
            .and_then(|map| map.iter().find(|(dep, _)| pred(dep)))
            .map(|(dep, meta)| (dep.clone(), meta.clone()))
        {
            return Some(found);
        }
        let r = self.rerun.as_ref()?;
        let discovered = r.discovered.lock().unwrap();
        discovered
            .iter()
            .find(|(dep, _)| pred(dep))
            .map(|(dep, meta)| (dep.clone(), meta.clone()))
    }

    /// The URL importers name the pre-bundle `file` by: a committed or planned
    /// entry, else one registered since and not bundled yet (Vite's
    /// isOptimizedDepFile covers a bundle before it is written).
    pub fn url_by_file(&self, file: &str) -> Option<String> {
        if let Some(meta) = self.entry_by_file(file) {
            return Some(meta.url);
        }
        let r = self.rerun.as_ref()?;
        let discovered = r.discovered.lock().unwrap();
        discovered
            .values()
            .find(|m| m.file == file)
            .map(|m| m.url.clone())
    }

    /// The live map's entry for `dep`, including a provisional one registered
    /// mid-compile, which a per-compile snapshot cannot see.
    pub fn meta_now(&self, dep: &str) -> Option<DepMeta> {
        self.rx.borrow().as_ref().and_then(|m| m.get(dep).cloned())
    }

    /// Vite's registerMissingImport, from the serve-time rewrite: a bare
    /// import that resolved into node_modules but is not pre-bundled. The
    /// returned meta points at the FUTURE bundle (file name and version are
    /// known now, Vite's getOptimizedDepPath), so the import rewrites to the
    /// optimized URL immediately and the dep route holds its requests until
    /// the debounced rerun commits. `needs_interop` is read off the resolved
    /// entry's source (Vite's extractExportsData); a bundle that disagrees
    /// later forces the reload path.
    pub fn register_missing(&self, dep: &str, needs_interop: bool) -> Option<DepMeta> {
        let r = self.rerun.as_ref()?;
        if !self.may_register(dep) {
            return None;
        }
        if let Some(meta) = self.meta_now(dep) {
            return Some(meta);
        }
        let meta = {
            let mut discovered = r.discovered.lock().unwrap();
            if let Some(meta) = discovered.get(dep) {
                return Some(meta.clone());
            }
            let file = flatten_dep_file(dep);
            discovered.insert(
                dep.to_string(),
                DepMeta {
                    file: file.clone(),
                    needs_interop,
                    url: String::new(),
                    file_hash: String::new(),
                },
            );
            // Hashing the set it joins (sorted, so registration order is
            // moot): Vite's getDiscoveredBrowserHash over known + missing.
            let version = browser_hash(&r.hash, &r.epoch, discovered.keys());
            let meta = DepMeta {
                url: dep_url(&file, &version),
                file,
                needs_interop,
                file_hash: String::new(),
            };
            discovered.insert(dep.to_string(), meta.clone());
            meta
        };
        r.pending.lock().unwrap().insert(dep.to_string());
        r.tx.send_modify(|cur| {
            if let Some(map) = cur {
                Arc::make_mut(map).insert(dep.to_string(), meta.clone());
            }
        });
        let _ = r.wake.send(());
        Some(meta)
    }

    /// A served pre-bundle file, its relative imports of entries pointed at
    /// the entries' current URLs ([`linked_entry_edits`], via [`LinkMemo`]).
    pub fn link_entries(&self, name: &str, code: Vec<u8>) -> Vec<u8> {
        match self.rx.borrow().clone() {
            Some(map) => self.link_memo.link(&map, name, code),
            None => code,
        }
    }

    /// Route gate for `/@oj-deps/<file>`, Vite's optimizedDepsPlugin.load: a
    /// pending dep's request waits for its rerun to commit (Vite awaits the
    /// dep's processing promise), and a `?v=` other than the one the entry
    /// carries when the request arrives is Vite's outdated-request 504, which
    /// a page mid-reload may still send. The version is checked on arrival,
    /// as Vite checks it before the await: a request held across the commit
    /// is served whatever version the commit gave the entry. Vite's check
    /// after the await compares the discovered dep's info, which its
    /// commitProcessing updates in place, with the committed entry, so the
    /// two agree even when the commit moved every version and reloads. The
    /// bundle the import waited for is served and the reload follows; a 504
    /// instead failed the dynamic import of a dependency installed after the
    /// server started (the rerun that bundled it moved a served dep's chunk),
    /// in the handler that ran it, a moment before the page reloaded.
    pub async fn await_dep(&self, file: &str, req_version: Option<&str>) -> DepServe {
        let mut rx = self.rx.clone();
        // Set once the request has waited: its version matched on arrival.
        let mut held = false;
        loop {
            enum St {
                Wait,
                Ready,
                Outdated,
            }
            let st = {
                let cur = rx.borrow_and_update();
                match cur
                    .as_ref()
                    .and_then(|m| m.iter().find(|(_, meta)| meta.file == file))
                {
                    // Not in the map: an older kept bundle file, served as-is.
                    None => St::Ready,
                    Some((dep, meta)) => {
                        let pending = self
                            .rerun
                            .as_ref()
                            .is_some_and(|r| r.pending.lock().unwrap().contains(dep));
                        if !held && req_version.is_some_and(|v| v != url_version(&meta.url)) {
                            St::Outdated
                        } else if pending {
                            St::Wait
                        } else {
                            St::Ready
                        }
                    }
                }
            };
            match st {
                St::Ready => return DepServe::Ready,
                St::Outdated => return DepServe::Outdated,
                St::Wait => {
                    held = true;
                    // Unbounded, as Vite's await of the dep's processing
                    // promise is: the rerun completing (or failing — both
                    // commit a map) flips the watch.
                    if rx.changed().await.is_err() {
                        return DepServe::Ready;
                    }
                }
            }
        }
    }

    /// `host`: the app's plugin host, which runs the scan when there is one;
    /// `rolldown`: the runtime the scan and bundles run on.
    pub fn prepare(
        root: &Path,
        version: &str,
        input: OptimizeInput,
        host: Option<Arc<crate::plugins::PluginHost>>,
        rolldown: &tokio::runtime::Handle,
        store: bool,
    ) -> Self {
        let dir = oj_cache::cache_root(root).join("deps");
        let hash = lockfile_hash(root, version, &input);
        let ledger = if store {
            DepLedger::in_store(&dir)
        } else {
            None
        };
        let epoch = if ledger.is_some() {
            String::new()
        } else {
            session_timestamp()
        };
        let (tx, rx) = watch::channel(None);

        // optimizeDeps.force: ignore any cached pre-bundle and always rebuild.
        let mut cached = (!input.force).then(|| load_manifest(&dir, &hash)).flatten();
        let manifest_version = cached.as_ref().map(|m| m.browser_hash.clone());
        // A cached manifest restores the previous session's discovered deps
        // (already committed in its map) and the version they were served under.
        let (initial_discovered, initial_version) = match &mut cached {
            Some(m) => {
                let mut seeded: std::collections::BTreeMap<String, DepMeta> = m
                    .discovered
                    .iter()
                    .filter_map(|d| m.map.get(d).map(|meta| (d.clone(), meta.clone())))
                    .collect();
                let version = if ledger.is_some() {
                    // With a ledger the version is the inputs' alone, whoever
                    // wrote the manifest: a session without the store (or
                    // an older tool) stamped its own, and keeping it would
                    // key this checkout's compiles apart from every other
                    // checkout's for as long as the lockfile stands. The
                    // ledger vouches for the bytes below, as it does for a
                    // commit's.
                    let canonical = browser_hash(&hash, &epoch, seeded.keys());
                    if canonical != m.browser_hash {
                        for meta in m.map.values_mut().chain(seeded.values_mut()) {
                            meta.url = dep_url(&meta.file, &canonical);
                        }
                    }
                    canonical
                } else {
                    m.browser_hash.clone()
                };
                (seeded, version)
            }
            // Vite's initDepsOptimizerMetadata: a cold session's base
            // version is salted too (with the epoch, when there is one),
            // since a source edit can change the dep set (and the bytes)
            // without changing the hash; the ledger's check catches bytes
            // that moved.
            None => (
                std::collections::BTreeMap::new(),
                browser_hash(&hash, &epoch, std::iter::empty()),
            ),
        };
        let base_version = initial_version.clone();
        let (wake, mut wake_rx) = tokio::sync::mpsc::unbounded_channel();
        let rerun = Arc::new(RerunState {
            hash: hash.clone(),
            epoch,
            ledger,
            tx,
            discovered: std::sync::Mutex::new(initial_discovered),
            pending: std::sync::Mutex::new(std::collections::HashSet::new()),
            wake,
            browser_version: std::sync::RwLock::new(initial_version),
            failed: std::sync::Mutex::new(std::collections::HashSet::new()),
            dead: std::sync::atomic::AtomicBool::new(false),
            exclude: input.exclude.clone(),
            discovery: effective_auto_discover(input.no_discovery),
            on_commit: std::sync::OnceLock::new(),
            crawl_end: std::sync::OnceLock::new(),
        });
        {
            let rerun = Arc::clone(&rerun);
            let root = root.to_path_buf();
            let dir = dir.clone();
            let base_version = base_version.clone();
            let cached_map = cached.map(|m| m.map);
            let rolldown = rolldown.clone();
            tokio::spawn(async move {
                match cached_map {
                    Some(mut map) => {
                        // The ledger must agree with the bytes this checkout
                        // serves under the manifest's URLs, as it must with a
                        // commit's: bytes it has seen under another version
                        // re-mint. A version the manifest did not hold is
                        // written back, so the next session starts from it.
                        if rerun.ledger.is_some() {
                            let mut version = rerun.browser_version.read().unwrap().clone();
                            if !ledger_agrees(&rerun, &map) {
                                version =
                                    remint(&rerun, &format!("{}+committed", rerun.hash), &mut map);
                                let mut discovered = rerun.discovered.lock().unwrap();
                                for meta in discovered.values_mut() {
                                    meta.url = dep_url(&meta.file, &version);
                                }
                                *rerun.browser_version.write().unwrap() = version.clone();
                            }
                            if manifest_version.as_deref() != Some(version.as_str()) {
                                let names: Vec<String> =
                                    rerun.discovered.lock().unwrap().keys().cloned().collect();
                                write_manifest(&dir, &hash, &version, names.iter(), &map);
                            }
                        }
                        let _ = rerun.tx.send(Some(Arc::new(map)));
                    }
                    None => {
                        // Vite's scanProcessing: source modules compile once the
                        // scan knows the deps, against the planned metadata,
                        // while the bundle runs; each dep's own requests wait
                        // for the commit (pending).
                        let planned: std::sync::Mutex<Option<DepMap>> = Default::default();
                        let publish = |map: DepMap| {
                            *planned.lock().unwrap() = Some(map.clone());
                            publish_plan(&rerun, map);
                        };
                        let mut bundled = run_optimizer(
                            &root,
                            &dir,
                            &input,
                            host.as_ref(),
                            &rolldown,
                            &Default::default(),
                            &base_version,
                            false,
                            Some(&publish),
                        )
                        .await;
                        let mut planned = planned.lock().unwrap().take();
                        let mut missed = std::collections::BTreeSet::new();
                        if let (Some(_), Some(plan)) = (&bundled, &mut planned) {
                            if input.hold_until_crawl_end != Some(false) {
                                hold_for_crawl_end(&rerun).await;
                                let late = scanner_missed(&rerun, plan);
                                if !late.is_empty() {
                                    let names = late.keys().cloned().collect();
                                    // A failed rebundle commits the first one; the
                                    // queued rerun retries the missed deps.
                                    if let Some(map) = run_optimizer(
                                        &root,
                                        &dir,
                                        &input,
                                        host.as_ref(),
                                        &rolldown,
                                        &names,
                                        &base_version,
                                        true,
                                        None,
                                    )
                                    .await
                                    {
                                        bundled = Some(map);
                                        plan.extend(late);
                                        missed = names;
                                    }
                                }
                            }
                        }
                        if bundled.is_none() {
                            // No pre-bundle at all (the run failed):
                            // discovery off, deps serve per-file.
                            rerun.dead.store(true, std::sync::atomic::Ordering::Release);
                            eprintln!(
                                "oj: dep pre-bundling unavailable; serving dependencies per-file"
                            );
                        }
                        let ok = bundled.is_some();
                        commit_initial(
                            &rerun,
                            bundled.unwrap_or_default(),
                            planned,
                            |map, version| {
                                // A failed run writes NO manifest: an empty one
                                // would warm-boot the next session into the
                                // same dead optimizer with discovery on.
                                if ok {
                                    write_manifest(&dir, &hash, version, missed.iter(), map);
                                }
                            },
                        );
                        tokio::task::spawn_blocking(crate::rolldown_runtime::release_freed_heap);
                    }
                }
                // Vite's debouncedProcessing: every registration slides the
                // window, the batch runs after a full quiet one, and a wake
                // landing during a rerun queues the next (one rerun in
                // flight ever, Vite's enqueuedRerun).
                while wake_rx.recv().await.is_some() {
                    debounce_wakes(&mut wake_rx, DEBOUNCE).await;
                    rerun_once(&rerun, &root, &dir, &hash, &input, host.as_ref(), &rolldown).await;
                }
            });
        }
        OptimizedDeps {
            rx,
            dir,
            version: base_version,
            rerun: Some(rerun),
            link_memo: LinkMemo::default(),
        }
    }
}

/// The initial pre-bundle's commit. Deps a compile discovered meanwhile keep
/// their provisional entries for the rerun that bundles them. A plan the
/// bundle disagrees with (another file, another interop, a dep more or less,
/// or no bundle at all) compiled modules against the wrong metadata: every
/// URL moves to a new version, so no compile key still matches a module
/// compiled against the plan, and the page reloads,
/// Vite's "optimized dependencies changed". Vite's committed browserHash is
/// unsalted, and so is this one with a ledger (every store commits one plan
/// under one URL); without one it keeps the session salt, so a later
/// session's contradicted plan never lands on this URL either. Bytes the
/// ledger has seen under another URL's version re-mint and reload the same
/// way. `persist` gets the bundled entries and their version before the
/// commit releases any held request, as Vite's commit writes the metadata
/// before resolving the processing promise.
fn commit_initial(
    rerun: &RerunState,
    mut map: DepMap,
    planned: Option<DepMap>,
    persist: impl FnOnce(&DepMap, &str),
) {
    let mut changed = planned.as_ref().is_some_and(|plan| !same_plan(plan, &map));
    let mut version = if changed {
        let version = browser_hash(
            &format!("{}+committed", rerun.hash),
            &rerun.epoch,
            map.keys(),
        );
        for meta in map.values_mut() {
            meta.url = dep_url(&meta.file, &version);
        }
        *rerun.browser_version.write().unwrap() = version.clone();
        version
    } else {
        // Every entry keeps the URL it was served under: the base version,
        // or a missed dep's registration version.
        if let Some(plan) = &planned {
            for (dep, meta) in map.iter_mut() {
                if let Some(p) = plan.get(dep) {
                    meta.url = p.url.clone();
                }
            }
        }
        rerun.browser_version.read().unwrap().clone()
    };
    if !ledger_agrees(rerun, &map) {
        version = remint(rerun, &format!("{}+committed", rerun.hash), &mut map);
        *rerun.browser_version.write().unwrap() = version.clone();
        changed = true;
    }
    persist(&map, &version);
    {
        let mut pending = rerun.pending.lock().unwrap();
        if let Some(plan) = &planned {
            for dep in plan.keys() {
                pending.remove(dep);
            }
        }
        let discovered = rerun.discovered.lock().unwrap();
        for dep in pending.iter() {
            if let Some(meta) = discovered.get(dep) {
                map.entry(dep.clone()).or_insert_with(|| meta.clone());
            }
        }
    }
    let _ = rerun.tx.send(Some(Arc::new(map)));
    if changed {
        if let Some(cb) = rerun.on_commit.get() {
            cb(&[]);
        }
    }
}

/// Vite's scanProcessing resolving: the scan's plan becomes the live map, so
/// source compiles (which wait for a map) proceed against it, while every
/// planned dep turns pending and its own requests wait for the commit.
fn publish_plan(rerun: &RerunState, map: DepMap) {
    rerun.pending.lock().unwrap().extend(map.keys().cloned());
    let _ = rerun.tx.send(Some(Arc::new(map)));
}

/// Vite's holdUntilCrawlEnd: the initial pre-bundle stays uncommitted (its
/// deps' requests held) until the static-import crawl ends, so the deps it
/// discovers can still join it. Unbounded, as Vite's wait for requests idle.
async fn hold_for_crawl_end(rerun: &RerunState) {
    if let Some(rx) = rerun.crawl_end.get() {
        let _ = rx.clone().wait_for(|done| *done).await;
    }
}

/// Vite's scannerMissedDeps at crawl end: deps a compile registered that the
/// scan's plan does not name, with the provisional meta they were served
/// under. The initial pre-bundle is redone with them rather than committed
/// and rerun.
fn scanner_missed(rerun: &RerunState, plan: &DepMap) -> DepMap {
    let pending = rerun.pending.lock().unwrap();
    let discovered = rerun.discovered.lock().unwrap();
    pending
        .iter()
        .filter(|dep| !plan.contains_key(*dep))
        .filter_map(|dep| discovered.get(dep).map(|m| (dep.clone(), m.clone())))
        .collect()
}

/// Whether a planned map names the same entries the bundle committed.
fn same_plan(plan: &DepMap, map: &DepMap) -> bool {
    plan.len() == map.len()
        && plan.iter().all(|(dep, p)| {
            map.get(dep)
                .is_some_and(|m| m.file == p.file && m.needs_interop == p.needs_interop)
        })
}

/// Vite's debounceMs.
const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

/// Vite's sliding debounce (debouncedProcessing clears and re-arms its timer
/// on every registration): returns once a full `window` passes with no wake,
/// having consumed every wake that arrived meanwhile, so a burst of
/// discoveries settles into one rerun.
async fn debounce_wakes(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    window: std::time::Duration,
) {
    loop {
        match tokio::time::timeout(window, rx.recv()).await {
            // A wake inside the window slides it.
            Ok(Some(())) => continue,
            // Channel closed (the OptimizedDeps dropped): nothing to wait for.
            Ok(None) => return,
            // A quiet window: the batch is settled.
            Err(_) => return,
        }
    }
}

/// One debounced re-optimization: bundle known + discovered, then Vite's
/// commit split. If no previously served entry changed (`fileHash`) and no
/// provisional interop guess was contradicted, every served URL stays valid
/// and nothing reloads; otherwise all URLs move to the batch version and the
/// commit callback invalidates caches and reloads the page.
async fn rerun_once(
    rerun: &Arc<RerunState>,
    root: &Path,
    dir: &Path,
    hash: &str,
    input: &OptimizeInput,
    host: Option<&Arc<crate::plugins::PluginHost>>,
    rolldown: &tokio::runtime::Handle,
) {
    let provisional = rerun.discovered.lock().unwrap().clone();
    let pending: Vec<String> = rerun.pending.lock().unwrap().iter().cloned().collect();
    if pending.is_empty() {
        return;
    }
    let names: std::collections::BTreeSet<String> = provisional.keys().cloned().collect();
    let candidate = browser_hash(hash, &rerun.epoch, names.iter());
    let Some(new_map) = run_optimizer(
        root, dir, input, host, rolldown, &names, &candidate, true, None,
    )
    .await
    else {
        // Park the batch as failed (importers recompile onto the per-file
        // path) instead of Vite's reset-and-retry, which can reload-loop a
        // persistently failing dep.
        eprintln!("oj: re-optimizing newly discovered dependencies failed; serving them per-file");
        oj_diag::emit(oj_diag::Event::new(
            oj_diag::Kind::OptimizeError,
            format!(
                "re-optimizing newly discovered dependencies failed; serving per-file: {}",
                pending.join(", ")
            ),
        ));
        fail_pending(rerun, &pending);
        return;
    };
    // A pending dep the bundle skipped (a linked package, a macro entry) must
    // not keep its phantom URL either.
    let skipped: Vec<String> = pending
        .iter()
        .filter(|d| !new_map.contains_key(*d))
        .cloned()
        .collect();
    if !skipped.is_empty() {
        eprintln!(
            "oj: {} could not be pre-bundled; serving per-file",
            skipped.join(", ")
        );
        fail_pending(rerun, &skipped);
    }
    // Deps registered while the bundle ran: their wakes are queued, the next
    // rerun bundles the union. The commit below carries their provisional
    // entries over so their URLs keep blocking at the dep route.
    let late: std::collections::HashSet<String> = {
        let p = rerun.pending.lock().unwrap();
        p.iter()
            .filter(|d| !pending.contains(*d))
            .cloned()
            .collect()
    };
    let old = rerun.tx.borrow().clone();
    let old_map = old.as_deref();
    // Vite's needsReload: a previously served entry whose bundle changed, a
    // dep that vanished, or a provisional interop guess the bundle disagrees
    // with (Vite's needsInteropMismatch). A still-pending (mid-rerun) dep is
    // not a vanished one; its own batch decides.
    let mut needs_reload = false;
    if let Some(old_map) = old_map {
        for (dep, old_meta) in old_map {
            if pending.contains(dep) || late.contains(dep) {
                continue;
            }
            match new_map.get(dep) {
                Some(n) if !old_meta.file_hash.is_empty() && n.file_hash == old_meta.file_hash => {}
                _ => {
                    needs_reload = true;
                    break;
                }
            }
        }
    }
    let newly: Vec<String> = pending
        .iter()
        .filter(|d| new_map.contains_key(*d))
        .cloned()
        .collect();
    for dep in &newly {
        if provisional.get(dep).map(|p| p.needs_interop)
            != new_map.get(dep).map(|n| n.needs_interop)
        {
            needs_reload = true;
        }
    }
    // Vite's "delaying reload as new dependencies have been found": a reload
    // commit while discoveries are still arriving would reload once per wave;
    // drop this result and let the queued wake rerun with the union, so one
    // reload lands at the end. Everything stays pending, the dep route keeps
    // holding.
    if needs_reload && !late.is_empty() {
        let _ = rerun.wake.send(());
        return;
    }
    {
        let mut p = rerun.pending.lock().unwrap();
        for dep in &pending {
            p.remove(dep);
        }
    }
    let mut final_map: DepMap = if needs_reload {
        // Every URL moves to the batch version, this batch's own deps
        // included (parse stamped it already): exactly Vite's commitProcessing
        // on needsReload, where each entry carries the new browserHash, an
        // in-flight request still holding a provisional version is an
        // outdated 504, and the full reload retires every older URL.
        new_map
    } else {
        // Served URLs stay valid: committed deps keep the version they were
        // served under, pending ones their provisional registration version.
        new_map
            .into_iter()
            .map(|(dep, mut meta)| {
                let keep = old_map
                    .and_then(|m| m.get(&dep))
                    .map(|o| url_version(&o.url).to_string())
                    .unwrap_or_else(|| candidate.clone());
                meta.url = dep_url(&meta.file, &keep);
                (dep, meta)
            })
            .collect()
    };
    let mut bv = if needs_reload {
        candidate.clone()
    } else {
        rerun.browser_version.read().unwrap().clone()
    };
    // Bytes some earlier session served under one of these URLs: every URL
    // moves to a version of these bytes, and the page reloads.
    if !ledger_agrees(rerun, &final_map) {
        bv = remint(rerun, hash, &mut final_map);
        needs_reload = true;
    }
    // The manifest holds only bundled entries (a provisional one points at a
    // file that does not exist yet, which would void the warm boot); the
    // committed map additionally carries every still-pending provisional
    // entry, read under the watch lock so a registration can never interleave
    // between snapshot and commit.
    write_manifest(dir, hash, &bv, names.iter(), &final_map);
    *rerun.browser_version.write().unwrap() = bv;
    rerun.tx.send_modify(|cur| {
        let prev = cur.take();
        let still = rerun.pending.lock().unwrap();
        *cur = Some(Arc::new(merge_pending(final_map, prev.as_deref(), &still)));
    });
    if needs_reload {
        if let Some(cb) = rerun.on_commit.get() {
            cb(&newly);
        }
    } else if !newly.is_empty() {
        println!("oj: new dependencies optimized: {}", newly.join(", "));
    }
}

/// The map a rerun commits: the bundle's output plus the provisional entry of
/// every still-pending dep (one registered while the bundle ran), carried
/// over from the live map so its URL keeps blocking at the dep route until
/// its own batch commits.
fn merge_pending(
    mut built: DepMap,
    prev: Option<&DepMap>,
    still_pending: &std::collections::HashSet<String>,
) -> DepMap {
    if let Some(prev) = prev {
        for dep in still_pending {
            if !built.contains_key(dep) {
                if let Some(meta) = prev.get(dep) {
                    built.insert(dep.clone(), meta.clone());
                }
            }
        }
    }
    built
}

/// A batch (or part of one) that could not bundle: drop the provisional
/// entries and decline future registrations, then reload so their importers
/// recompile onto the per-file path.
fn fail_pending(rerun: &Arc<RerunState>, deps: &[String]) {
    {
        let mut discovered = rerun.discovered.lock().unwrap();
        let mut pending = rerun.pending.lock().unwrap();
        let mut failed = rerun.failed.lock().unwrap();
        for dep in deps {
            discovered.remove(dep);
            pending.remove(dep);
            failed.insert(dep.clone());
        }
    }
    rerun.tx.send_modify(|cur| {
        if let Some(map) = cur {
            let m = Arc::make_mut(map);
            for dep in deps {
                m.remove(dep);
            }
        }
    });
    if let Some(cb) = rerun.on_commit.get() {
        cb(&[]);
    }
}

/// Vite's default: the optimizer crawls the app for deps unless
/// `optimizeDeps.noDiscovery` is set, which leaves only `include`.
fn effective_auto_discover(no_discovery: Option<bool>) -> bool {
    !no_discovery.unwrap_or(false)
}

#[derive(Default, Clone)]
pub struct OptimizeInput {
    pub no_discovery: Option<bool>,
    /// `optimizeDeps.holdUntilCrawlEnd`; unset is Vite's default, true.
    pub hold_until_crawl_end: Option<bool>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub entries: Vec<String>,
    /// `build.rolldownOptions.input`: the scan's entries when
    /// `optimizeDeps.entries` is unset, before the html glob (Vite's
    /// computeEntries order).
    pub build_inputs: Vec<String>,
    /// `build.outDir`: the scan's html glob skips it.
    pub build_out_dir: String,
    pub dedupe: Vec<String>,
    pub alias: Vec<(String, String)>,
    /// `optimizeDeps.force`: bypass the cached pre-bundle and rebuild.
    pub force: bool,
    /// `optimizeDeps.esbuildOptions`/`rolldownOptions`: forwarded to the sidecar.
    pub bundler_options: Option<serde_json::Value>,
    /// `optimizeDeps.rolldownOptions` as written; Vite spreads it into the
    /// scan and the bundle.
    pub rolldown_options: Option<serde_json::Value>,
    /// The Rust resolver's settings, so the pre-bundle resolves every dep to the
    /// same file the dev server serves (Vite uses one resolver for both).
    pub conditions: Vec<String>,
    pub main_fields: Vec<String>,
    pub extensions: Vec<String>,
    pub preserve_symlinks: bool,
    /// Vite's `--mode` (getConfigHash folds `define: NODE_ENV || mode`): a dep
    /// prebundled for `development` is not the `production` one.
    pub mode: String,
    /// Vite's `process.env.NODE_ENV || mode`, defined into every dep bundle.
    pub node_env: String,
    /// The app's plugin names (Vite's getConfigHash `plugins`): the scan
    /// resolves through them, so a plugin change can change the dep set.
    pub plugin_names: Vec<String>,
    /// `optimizeDeps.needsInterop`: force `needsInterop: true` whatever the
    /// bundle's export shape (Vite's needsInterop()).
    pub needs_interop: Vec<String>,
    /// How the app's Vite applies tsconfig `paths`: the scan follows it.
    pub tsconfig_paths: oj_resolver::TsconfigPaths,
    /// Vite's top-level `tsconfig` option.
    pub tsconfig_file: Option<std::path::PathBuf>,
}

/// Prebundle mainFields: the resolved config's list with Vite's `pkg.main`
/// fallback appended last, since the sidecar bundler walks the list verbatim.
pub fn optimizer_main_fields(config: &oj_config::OjConfig) -> Vec<String> {
    oj_resolver::with_main_fallback(
        oj_config::resolve_main_fields(config).unwrap_or_else(oj_resolver::default_main_fields),
    )
}

/// Vite's lockfileFormats: each lockfile paired with the patch-package
/// directory whose mtime must also invalidate the prebundle (checkPatchesDir).
const LOCKFILES: &[(&str, Option<&str>)] = &[
    ("node_modules/.pnpm/lock.yaml", None),
    ("node_modules/.package-lock.json", Some("patches")),
    ("node_modules/.yarn-state.yml", None),
    ("bun.lock", Some("patches")),
    (".rush/temp/shrinkwrap-deps.json", None),
    ("aube-lock.yaml", None),
    ("nub.lock", Some("patches")),
    (".pnp.cjs", Some(".yarn/patches")),
    (".pnp.js", Some(".yarn/patches")),
    ("node_modules/.yarn-integrity", Some("patches")),
    ("bun.lockb", Some("patches")),
    // Top-level lockfiles oj has always keyed on (Vite reads the installed
    // node_modules mirrors above instead; hashing both is a superset).
    ("package-lock.json", Some("patches")),
    ("yarn.lock", Some(".yarn/patches")),
    ("pnpm-lock.yaml", None),
    ("deno.lock", None),
];

/// Fold every lockfile in the nearest ancestor directory that has one (Vite's
/// lookupFile), plus the patch files beside it by name and content (Vite
/// hashes the patches dir's mtime, which differs per checkout and would keep
/// two worktrees of one app from sharing a single entry), into `hasher`.
pub(crate) fn hash_lockfiles(root: &Path, hasher: &mut blake3::Hasher) {
    let mut dir = Some(root);
    while let Some(d) = dir {
        let mut found = false;
        for (name, patches) in LOCKFILES {
            if let Ok(bytes) = std::fs::read(d.join(name)) {
                found = true;
                hasher.update(name.as_bytes());
                hasher.update(&bytes);
                if let Some(patches) = patches {
                    hash_patch_files(&d.join(patches), hasher);
                }
            }
        }
        if found {
            return;
        }
        dir = d.parent();
    }
}

/// The files of a patch directory (`patches/`, patch-package's and pnpm's),
/// sorted by name, each with its content.
fn hash_patch_files(dir: &Path, hasher: &mut blake3::Hasher) {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    for file in files {
        if let Ok(bytes) = std::fs::read(&file) {
            hasher.update(b"\0p");
            hasher.update(file.file_name().unwrap_or_default().as_encoded_bytes());
            hasher.update(b"\0");
            hasher.update(&bytes);
        }
    }
}

/// Folds each entry of each list into `hasher`, prefixed by its list's tag.
fn hash_tagged_lists(hasher: &mut blake3::Hasher, lists: &[(&[u8], &Vec<String>)]) {
    for (tag, list) in lists {
        for entry in *list {
            hasher.update(tag);
            hasher.update(entry.as_bytes());
        }
    }
}

/// Bumped when the pre-bundle's output changes for the same inputs.
const PREBUNDLE_FORMAT: &str = "\0prebundle:3";

fn lockfile_hash(root: &Path, version: &str, input: &OptimizeInput) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(version.as_bytes());
    hash_lockfiles(root, &mut hasher);
    if let Ok(bytes) = std::fs::read(root.join("package.json")) {
        hasher.update(b"package.json");
        hasher.update(&bytes);
    }
    hasher.update(b"\0mode=");
    hasher.update(input.mode.as_bytes());
    hasher.update(b"\0node_env=");
    hasher.update(input.node_env.as_bytes());
    let workspace = crate::rewrite::workspace_of(root);
    // Entries and build inputs are absolute paths when a plugin resolves
    // them (a Start plugin's client entry): the worktree-independent
    // spelling, like an alias target's, so two checkouts of one app key one
    // prebundle, mint one dep version and share the modules compiled against
    // it. A name or a glob passes through unchanged.
    let relocate = |list: &Vec<String>| -> Vec<String> {
        list.iter()
            .map(|entry| oj_cache::store::salt_key(root, &workspace, Path::new(entry)))
            .collect()
    };
    let (entries, build_inputs) = (relocate(&input.entries), relocate(&input.build_inputs));
    // Fold the optimizer config into the key so include/exclude/entries/dedupe/alias
    // changes invalidate a stale prebundle.
    hash_tagged_lists(
        &mut hasher,
        &[
            (b"\0i", &input.include),
            (b"\0x", &input.exclude),
            (b"\0e", &entries),
            (b"\0b", &build_inputs),
            (b"\0d", &input.dedupe),
            (b"\0n", &input.needs_interop),
            (b"\0p", &input.plugin_names),
        ],
    );
    hasher.update(b"\0bo=");
    hasher.update(input.build_out_dir.as_bytes());
    hasher.update(format!("\0tp={:?}:{:?}", input.tsconfig_paths, input.tsconfig_file).as_bytes());
    for (find, replacement) in &input.alias {
        hasher.update(b"\0a");
        hasher.update(find.as_bytes());
        hasher.update(b"=");
        // Alias targets are absolute paths inside the app or, in a monorepo,
        // a workspace sibling: hash the worktree-independent spelling so the
        // same vite.config in two worktrees yields one prebundle key.
        hasher
            .update(oj_cache::store::salt_key(root, &workspace, Path::new(replacement)).as_bytes());
    }
    hasher.update(
        format!(
            "\0discovery:{}",
            effective_auto_discover(input.no_discovery)
        )
        .as_bytes(),
    );
    // The pre-bundle's own shape: a change to how oj bundles deps must not
    // reuse the files an older oj wrote under the same lockfile.
    hasher.update(PREBUNDLE_FORMAT.as_bytes());
    if let Some(opts) = &input.bundler_options {
        hasher.update(b"\0o");
        hasher.update(opts.to_string().as_bytes());
    }
    hash_tagged_lists(
        &mut hasher,
        &[
            (b"\0c", &input.conditions),
            (b"\0m", &input.main_fields),
            (b"\0t", &input.extensions),
        ],
    );
    hasher.update(&[b'\0', b's', input.preserve_symlinks as u8]);
    hasher.finalize().to_hex().to_string()
}

fn parse_metadata(v: &serde_json::Value, version: &str) -> Option<DepMap> {
    let obj = v.as_object()?;
    let version = version.get(..8).unwrap_or(version);
    let mut map = DepMap::new();
    for (dep, meta) in obj {
        let file = meta.get("file")?.as_str()?.to_string();
        let needs_interop = meta
            .get("needsInterop")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        // Per-dep version override: after a no-reload commit, deps keep the
        // version they were first served under instead of the batch's.
        let v = meta.get("v").and_then(|v| v.as_str()).unwrap_or(version);
        let file_hash = meta
            .get("fileHash")
            .and_then(|h| h.as_str())
            .unwrap_or_default()
            .to_string();
        map.insert(
            dep.clone(),
            DepMeta {
                url: dep_url(&file, v),
                file,
                needs_interop,
                file_hash,
            },
        );
    }
    Some(map)
}

/// The warm-boot manifest, written from the committed map so per-dep versions
/// and file hashes survive a restart (Vite persists its _metadata the same way).
fn write_manifest<'a>(
    dir: &Path,
    hash: &str,
    browser_version: &str,
    discovered: impl Iterator<Item = &'a String>,
    map: &DepMap,
) {
    let metadata: serde_json::Map<String, serde_json::Value> = map
        .iter()
        .map(|(dep, m)| {
            (
                dep.clone(),
                serde_json::json!({
                    "file": m.file,
                    "needsInterop": m.needs_interop,
                    "fileHash": m.file_hash,
                    "v": url_version(&m.url),
                }),
            )
        })
        .collect();
    let manifest = serde_json::json!({
        "hash": hash,
        "browserHash": browser_version,
        "discovered": discovered.collect::<Vec<_>>(),
        "metadata": metadata,
    });
    let _ = std::fs::write(dir.join("manifest.json"), manifest.to_string());
}

struct Manifest {
    map: DepMap,
    /// Deps discovered at serve time in a previous session (their bundles are
    /// already in `map`); the next rerun must keep carrying them.
    discovered: std::collections::BTreeSet<String>,
    /// The version the persisted URLs were written with: the base short hash
    /// until a rerun happened, then the discovered-set hash.
    browser_hash: String,
}

fn load_manifest(dir: &Path, hash: &str) -> Option<Manifest> {
    let raw = std::fs::read_to_string(dir.join("manifest.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if v.get("hash")?.as_str()? != hash {
        return None;
    }
    let browser_hash = v
        .get("browserHash")
        .and_then(|b| b.as_str())
        .unwrap_or(hash.get(..8).unwrap_or(hash))
        .to_string();
    let map = parse_metadata(v.get("metadata")?, &browser_hash)?;
    for m in map.values() {
        if !dir.join(&m.file).exists() {
            return None;
        }
    }
    let discovered = v
        .get("discovered")
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Some(Manifest {
        map,
        discovered,
        browser_hash,
    })
}

/// One optimizer run: the scan (through the plugins when there is a host),
/// then the bundle into `dir`. `discovered` are deps the dev server found
/// that the bundle must take too; `browser_version` is the version the
/// emitted URLs carry, and `keep_existing` leaves the previous bundle's
/// files in place so a page that predates the rerun keeps loading until the
/// reload lands. `on_plan` (the initial run only) gets the metadata the
/// bundle is planned to commit as soon as the scan knows it.
#[allow(clippy::too_many_arguments)]
async fn run_optimizer(
    root: &Path,
    dir: &Path,
    input: &OptimizeInput,
    host: Option<&Arc<crate::plugins::PluginHost>>,
    rolldown: &tokio::runtime::Handle,
    discovered: &std::collections::BTreeSet<String>,
    browser_version: &str,
    keep_existing: bool,
    on_plan: Option<&(dyn Fn(DepMap) + Sync)>,
) -> Option<DepMap> {
    // react/jsx-dev-runtime is always prebundled (oj injects the dev JSX
    // runtime), but as oj's own implicit include: unlike the user's list it
    // must not warn when the app has no React.
    let implicit =
        std::iter::once("react/jsx-dev-runtime".to_string()).chain(discovered.iter().cloned());
    let prebundle = Arc::new(crate::prebundle::Prebundle::new(
        root,
        dir,
        input,
        implicit,
        keep_existing,
        rolldown,
    ));
    let scanned = prebundle.scan(host).await;
    if let Some(plan) = on_plan {
        let provisional = prebundle.provisional(&prebundle.plan(&scanned, false));
        plan(dep_map(provisional, browser_version));
    }
    // Unbounded, as Vite's optimizer run is: a large dep set bundles as long
    // as it needs.
    match prebundle.bundle(&prebundle.plan(&scanned, true)).await {
        Ok(built) => Some(dep_map(built, browser_version)),
        Err(e) => {
            eprintln!("oj: optimizer failed: {e}");
            oj_diag::emit(oj_diag::Event::new(
                oj_diag::Kind::OptimizeError,
                format!("optimizer failed: {e}"),
            ));
            None
        }
    }
}

/// A run's per-dep results as the map the dev server serves from, every URL
/// under `version` (the first eight characters, as in a manifest).
fn dep_map(
    built: std::collections::BTreeMap<String, crate::prebundle::Prebuilt>,
    version: &str,
) -> DepMap {
    let version = version.get(..8).unwrap_or(version);
    built
        .into_iter()
        .map(|(dep, b)| {
            let meta = DepMeta {
                url: dep_url(&b.file, version),
                file: b.file,
                needs_interop: b.needs_interop,
                file_hash: b.file_hash,
            };
            (dep, meta)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(
        include: &[&str],
        exclude: &[&str],
        entries: &[&str],
        dedupe: &[&str],
    ) -> OptimizeInput {
        OptimizeInput {
            include: include.iter().map(|s| s.to_string()).collect(),
            exclude: exclude.iter().map(|s| s.to_string()).collect(),
            entries: entries.iter().map(|s| s.to_string()).collect(),
            dedupe: dedupe.iter().map(|s| s.to_string()).collect(),
            alias: Vec::new(),
            ..Default::default()
        }
    }

    // The dep ledger is written from more than one thread of a process (two
    // optimizer runs committing at once): each gets its own aside file, one
    // record lands, and no aside file is left behind.
    #[test]
    fn the_ledger_writes_a_record_once_from_many_threads_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let writers: Vec<_> = (0..16u8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || write_once(&path, &[i; 64]))
            })
            .collect();
        for w in writers {
            assert!(w.join().unwrap(), "every writer sees a record landed");
        }
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.len() == 64 && bytes.iter().all(|b| *b == bytes[0]),
            "one writer's whole record, never a mix"
        );
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["record"], "no aside file left: {names:?}");
        // The aside name is not a function of the pid and the clock alone.
        let symlinked = dir.path().join("planted");
        std::os::unix::fs::symlink(dir.path().join("victim"), &symlinked).unwrap();
        assert!(
            oj_cache::integrity::write_new(&symlinked, b"x").is_err(),
            "a planted link is refused, not written through"
        );
        assert!(!dir.path().join("victim").exists());
    }

    // Vite's pkg.main fallback: "main" is appended last so a dep that resolves
    // in the dev server never fails the prebundle under a Vite-shaped list.
    #[test]
    fn optimizer_main_fields_append_vites_main_fallback() {
        let from = |json: &str| -> oj_config::OjConfig { serde_json::from_str(json).unwrap() };
        assert_eq!(
            optimizer_main_fields(&from(
                r#"{ "resolve": { "mainFields": ["browser", "module", "jsnext:main", "jsnext"] } }"#
            )),
            ["browser", "module", "jsnext:main", "jsnext", "main"].map(String::from)
        );
        // A configured "main" is never duplicated or outranked.
        assert_eq!(
            optimizer_main_fields(&from(
                r#"{ "resolve": { "mainFields": ["main", "module"] } }"#
            )),
            ["main", "module"].map(String::from)
        );
        // No user list: the dev resolver's defaults (already main-terminated).
        assert_eq!(
            optimizer_main_fields(&from("{}")),
            oj_resolver::default_main_fields()
        );
    }

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in files {
            std::fs::write(dir.path().join(name), contents).unwrap();
        }
        dir
    }

    #[test]
    fn every_optimizer_list_is_distinguishable_in_the_key() {
        let dir = project(&[("package.json", r#"{"name":"app"}"#)]);
        let root = dir.path();
        let key = |i: &OptimizeInput| lockfile_hash(root, "0.0.1", i);

        // The same package in a different list must not reuse a prebundle: an
        // excluded dep is not a prebundled one.
        let base = key(&input(&["react"], &[], &[], &[]));
        assert_ne!(
            base,
            key(&input(&[], &["react"], &[], &[])),
            "include vs exclude"
        );
        assert_ne!(
            base,
            key(&input(&[], &[], &["react"], &[])),
            "include vs entries"
        );
        assert_ne!(
            base,
            key(&input(&[], &[], &[], &["react"])),
            "include vs dedupe"
        );
        let forced = OptimizeInput {
            include: vec!["react".into()],
            needs_interop: vec!["react".into()],
            ..Default::default()
        };
        assert_ne!(base, key(&forced), "needsInterop is part of the key");
        // A plugin added or removed can change what the scan resolves (Vite's
        // getConfigHash keys on the plugin names).
        let with_plugin = OptimizeInput {
            include: vec!["react".into()],
            plugin_names: vec!["app-icons".into()],
            ..Default::default()
        };
        assert_ne!(base, key(&with_plugin), "plugin names are part of the key");
        // ...and neither may a list boundary that merely moves an item across it.
        assert_ne!(
            key(&input(&["a"], &["b"], &[], &[])),
            key(&input(&["a", "b"], &[], &[], &[])),
            "moving an entry across the include/exclude boundary"
        );
        assert_ne!(
            key(&input(&[], &[], &["a", "b"], &[])),
            key(&input(&[], &[], &["a"], &["b"])),
            "moving an entry across the entries/dedupe boundary"
        );
    }

    #[test]
    fn the_key_covers_the_lockfiles_the_version_and_the_aliases() {
        let dir = project(&[
            (
                "package.json",
                r#"{"name":"app","dependencies":{"react":"18"}}"#,
            ),
            ("package-lock.json", r#"{"lockfileVersion":3}"#),
        ]);
        let root = dir.path();
        let empty = OptimizeInput::default();
        let base = lockfile_hash(root, "0.0.1", &empty);

        assert_eq!(base, lockfile_hash(root, "0.0.1", &empty), "deterministic");
        assert_ne!(base, lockfile_hash(root, "0.0.2", &empty), "tool version");

        std::fs::write(root.join("package-lock.json"), r#"{"lockfileVersion":4}"#).unwrap();
        let after_lock = lockfile_hash(root, "0.0.1", &empty);
        assert_ne!(base, after_lock, "a lockfile change must invalidate");

        let dev = OptimizeInput {
            mode: "development".into(),
            ..OptimizeInput::default()
        };
        let prod = OptimizeInput {
            mode: "production".into(),
            ..OptimizeInput::default()
        };
        assert_ne!(
            lockfile_hash(root, "0.0.1", &dev),
            lockfile_hash(root, "0.0.1", &prod),
            "mode"
        );
        let prod_env = OptimizeInput {
            node_env: "production".into(),
            ..OptimizeInput::default()
        };
        assert_ne!(
            lockfile_hash(root, "0.0.1", &empty),
            lockfile_hash(root, "0.0.1", &prod_env),
            "NODE_ENV"
        );
        let with_build_input = OptimizeInput {
            build_inputs: vec!["src/main.ts".into()],
            ..OptimizeInput::default()
        };
        assert_ne!(
            lockfile_hash(root, "0.0.1", &empty),
            lockfile_hash(root, "0.0.1", &with_build_input),
            "build inputs feed the scan entries"
        );
        let with_out_dir = OptimizeInput {
            build_out_dir: "build".into(),
            ..OptimizeInput::default()
        };
        assert_ne!(
            lockfile_hash(root, "0.0.1", &empty),
            lockfile_hash(root, "0.0.1", &with_out_dir),
            "build outDir shapes the html glob"
        );

        let aliased = OptimizeInput {
            alias: vec![("~".into(), "./src".into())],
            ..OptimizeInput::default()
        };
        assert_ne!(after_lock, lockfile_hash(root, "0.0.1", &aliased), "alias");
        let swapped = OptimizeInput {
            alias: vec![("./src".into(), "~".into())],
            ..OptimizeInput::default()
        };
        assert_ne!(
            lockfile_hash(root, "0.0.1", &aliased),
            lockfile_hash(root, "0.0.1", &swapped),
            "an alias is directional"
        );
    }

    #[test]
    fn every_vite_lockfile_format_and_the_patches_dir_key_the_prebundle() {
        let dir = project(&[("package.json", r#"{"name":"app"}"#)]);
        let root = dir.path();
        let empty = OptimizeInput::default();
        let key = || lockfile_hash(root, "v", &empty);
        let bare = key();

        // Text bun.lock and deno.lock (audit: only bun.lockb was keyed).
        std::fs::write(root.join("bun.lock"), "{}").unwrap();
        let bun = key();
        assert_ne!(bare, bun, "bun.lock");
        std::fs::write(root.join("bun.lock"), "{\"a\":1}").unwrap();
        assert_ne!(bun, key(), "bun.lock content");
        std::fs::remove_file(root.join("bun.lock")).unwrap();
        std::fs::write(root.join("deno.lock"), "{}").unwrap();
        assert_ne!(bare, key(), "deno.lock");
        std::fs::remove_file(root.join("deno.lock")).unwrap();

        // The installed mirror Vite reads (node_modules/.package-lock.json).
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules/.package-lock.json"), "{}").unwrap();
        let installed = key();
        assert_ne!(bare, installed, "node_modules/.package-lock.json");

        // patch-package: the patch files next to an npm lockfile are part of
        // the key by content (Vite's checkPatchesDir keys the dir's mtime),
        // so re-patching a dep re-bundles and an empty dir changes nothing.
        std::fs::create_dir_all(root.join("patches")).unwrap();
        assert_eq!(installed, key(), "an empty patches dir is no input");
        std::fs::write(root.join("patches/dep+1.0.0.patch"), "--- a\n+++ b\n").unwrap();
        let patched = key();
        assert_ne!(installed, patched, "a patch file");
        assert_eq!(patched, key(), "deterministic while nothing changes");
        std::fs::write(root.join("patches/dep+1.0.0.patch"), "--- a\n+++ c\n").unwrap();
        assert_ne!(patched, key(), "a patch's content");
    }

    #[test]
    fn the_lockfile_is_looked_up_in_ancestor_directories() {
        // A workspace package's prebundle keys on the monorepo lockfile above it
        // (Vite's lookupFile walks up from root).
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("packages/app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("package.json"), r#"{"name":"app"}"#).unwrap();
        let empty = OptimizeInput::default();
        let before = lockfile_hash(&app, "v", &empty);
        std::fs::write(dir.path().join("pnpm-lock.yaml"), "lockfileVersion: 9").unwrap();
        let after = lockfile_hash(&app, "v", &empty);
        assert_ne!(before, after, "ancestor lockfile is keyed");
        std::fs::write(dir.path().join("pnpm-lock.yaml"), "lockfileVersion: 10").unwrap();
        assert_ne!(
            after,
            lockfile_hash(&app, "v", &empty),
            "and its content matters"
        );
    }

    #[test]
    fn a_manifest_is_only_reused_when_its_hash_and_its_files_are_there() {
        let dir = tempfile::tempdir().unwrap();
        let deps = dir.path().join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(deps.join("react.js"), "export default 1;").unwrap();
        std::fs::write(
            deps.join("manifest.json"),
            r#"{"hash":"abc","metadata":{"react":{"file":"react.js","needsInterop":false}}}"#,
        )
        .unwrap();

        let m = load_manifest(&deps, "abc").expect("matching hash loads");
        assert_eq!(m.map["react"].file, "react.js");
        assert_eq!(m.map["react"].url, "/@oj-deps/react.js?v=abc");
        assert!(!m.map["react"].needs_interop);
        assert!(
            m.discovered.is_empty() && m.browser_hash == "abc",
            "no rerun persisted"
        );

        // A rerun's manifest restores the discovered set and the bumped
        // version its URLs were written with.
        std::fs::write(
            deps.join("manifest.json"),
            r#"{"hash":"abc","browserHash":"feedf00d","discovered":["latedep"],"metadata":{"react":{"file":"react.js","needsInterop":false}}}"#,
        )
        .unwrap();
        let rerun = load_manifest(&deps, "abc").expect("rerun manifest loads");
        assert_eq!(rerun.browser_hash, "feedf00d");
        assert_eq!(rerun.map["react"].url, "/@oj-deps/react.js?v=feedf00d");
        assert_eq!(
            rerun.discovered.iter().cloned().collect::<Vec<_>>(),
            ["latedep"]
        );
        std::fs::write(
            deps.join("manifest.json"),
            r#"{"hash":"abc","metadata":{"react":{"file":"react.js","needsInterop":false}}}"#,
        )
        .unwrap();

        assert!(load_manifest(&deps, "different").is_none(), "stale hash");

        // A manifest whose prebundle is gone is not a warm cache.
        std::fs::remove_file(deps.join("react.js")).unwrap();
        assert!(load_manifest(&deps, "abc").is_none(), "missing dep file");
    }

    #[test]
    fn a_malformed_manifest_is_a_miss_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let deps = dir.path().join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        for contents in [
            "",
            "{",
            "null",
            "[]",
            r#"{"metadata":{}}"#,
            r#"{"hash":"abc"}"#,
            r#"{"hash":123,"metadata":{}}"#,
            r#"{"hash":"abc","metadata":[]}"#,
            r#"{"hash":"abc","metadata":{"react":{}}}"#,
            r#"{"hash":"abc","metadata":{"react":{"file":42}}}"#,
        ] {
            std::fs::write(deps.join("manifest.json"), contents).unwrap();
            assert!(
                load_manifest(&deps, "abc").is_none(),
                "accepted {contents:?}"
            );
        }
        // An empty metadata object is a legitimate warm cache with no deps.
        std::fs::write(
            deps.join("manifest.json"),
            r#"{"hash":"abc","metadata":{}}"#,
        )
        .unwrap();
        assert!(load_manifest(&deps, "abc")
            .expect("empty is valid")
            .map
            .is_empty());
    }

    fn test_deps(discovery: bool, exclude: Vec<String>) -> OptimizedDeps {
        let (tx, rx) = watch::channel(Some(Arc::new(DepMap::new())));
        let (wake, _wake_rx) = tokio::sync::mpsc::unbounded_channel();
        let rerun = Arc::new(RerunState {
            hash: "testhash".into(),
            epoch: session_timestamp(),
            ledger: None,
            tx,
            discovered: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            pending: std::sync::Mutex::new(std::collections::HashSet::new()),
            wake,
            browser_version: std::sync::RwLock::new("00000000".into()),
            failed: std::sync::Mutex::new(std::collections::HashSet::new()),
            dead: std::sync::atomic::AtomicBool::new(false),
            exclude,
            discovery,
            on_commit: std::sync::OnceLock::new(),
            crawl_end: std::sync::OnceLock::new(),
        });
        OptimizedDeps {
            rx,
            dir: PathBuf::new(),
            version: "00000000".into(),
            rerun: Some(rerun),
            link_memo: LinkMemo::default(),
        }
    }

    #[test]
    fn registration_declines_excluded_failed_dead_and_no_discovery() {
        let deps = test_deps(true, vec!["left-out".into()]);
        assert!(deps.may_register("lodash"));
        assert!(!deps.may_register("left-out"));
        assert!(
            !deps.may_register("left-out/sub"),
            "exclude covers subpaths"
        );
        let r = deps.rerun.as_ref().unwrap();
        r.failed.lock().unwrap().insert("broken".into());
        assert!(deps.register_missing("broken", false).is_none());
        // A dead optimizer (no rolldown found, the initial run failed): no
        // registration, no phantom URL, every dep keeps the per-file path.
        r.dead.store(true, std::sync::atomic::Ordering::Release);
        assert!(!deps.may_register("lodash"));
        assert!(deps.register_missing("lodash", false).is_none());
        assert!(deps.meta_now("lodash").is_none());
        let off = test_deps(false, vec![]);
        assert!(!off.may_register("lodash"), "noDiscovery declines all");
    }

    #[test]
    fn registration_rewrites_to_the_future_url() {
        let deps = test_deps(true, vec![]);
        let meta = deps.register_missing("@scope/pkg", true).unwrap();
        assert_eq!(meta.file, "scope_pkg.mjs");
        assert!(meta.url.starts_with("/@oj-deps/scope_pkg.mjs?v="));
        assert!(meta.needs_interop);
        let live = deps.meta_now("@scope/pkg").expect("live map sees it");
        assert_eq!(live.url, meta.url);
        let again = deps.register_missing("@scope/pkg", true).unwrap();
        assert_eq!(again.url, meta.url, "re-registration is idempotent");
    }

    #[test]
    fn entry_urls_name_each_entry_by_its_own_version() {
        // Vite's resolve versions an optimized file with that dep's own
        // browserHash (optimizedDepInfoFromFile), not one global version: a
        // dep discovered after boot carries its discovered set's version.
        let deps = test_deps(true, vec![]);
        let meta = deps.register_missing("date-fns/locale", false).unwrap();
        let urls = deps.entry_urls();
        assert_eq!(urls.get(&meta.file), Some(&meta.url));
        assert_ne!(url_version(&meta.url), deps.version(), "{}", meta.url);

        // An entry without a version query (an unversioned meta) is no
        // preload target: importers name it bare, as the href already is.
        let mut map = DepMap::new();
        map.insert(
            "bare".into(),
            DepMeta {
                file: "bare.mjs".into(),
                needs_interop: false,
                url: "/@oj-deps/bare.mjs".into(),
                file_hash: String::new(),
            },
        );
        let _ = deps.rerun.as_ref().unwrap().tx.send(Some(Arc::new(map)));
        assert!(deps.entry_urls().is_empty());
    }

    #[test]
    fn without_a_ledger_a_later_session_never_reuses_a_discovered_url() {
        // Same hash, same discovered set, a new optimizer (a restart, or a
        // boot after the cache was cleared): its bundle may differ, and the
        // first session's URL is cached immutable. With no ledger to vouch
        // for the bytes, the URL must differ.
        let first = test_deps(true, vec![]);
        let url = first
            .register_missing("date-fns/locale", false)
            .unwrap()
            .url;
        std::thread::sleep(std::time::Duration::from_millis(1));
        let second = test_deps(true, vec![]);
        let again = second.register_missing("date-fns/locale", false).unwrap();
        assert!(again.url.starts_with("/@oj-deps/date-fns_locale.mjs?v="));
        assert_ne!(again.url, url);
    }

    #[tokio::test(start_paused = true)]
    async fn debounce_slides_per_wake_and_drains_the_burst() {
        let window = std::time::Duration::from_millis(100);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(()).unwrap();
        rx.recv().await; // the loop's outer recv consumed the first wake
        let start = tokio::time::Instant::now();
        let waiter = tokio::spawn(async move {
            debounce_wakes(&mut rx, window).await;
            (start.elapsed(), rx)
        });
        // Two registrations inside successive windows: each slides it.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        tx.send(()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        tx.send(()).unwrap();
        let (elapsed, mut rx) = waiter.await.unwrap();
        assert_eq!(
            elapsed,
            std::time::Duration::from_millis(220),
            "60 + 60, then one full quiet window"
        );
        assert!(
            rx.try_recv().is_err(),
            "every wake of the burst joined the one batch"
        );
    }

    #[test]
    fn merge_pending_carries_mid_rerun_registrations() {
        let meta = |file: &str| DepMeta {
            file: file.into(),
            needs_interop: false,
            url: dep_url(file, "aaaaaaaa"),
            file_hash: String::new(),
        };
        let mut prev = DepMap::new();
        prev.insert("early".into(), meta("early.mjs"));
        prev.insert("late".into(), meta("late.mjs"));
        let mut built = DepMap::new();
        built.insert(
            "early".into(),
            DepMeta {
                file_hash: "bb".into(),
                ..meta("early.mjs")
            },
        );
        let still: std::collections::HashSet<String> = ["late".to_string()].into_iter().collect();
        let out = merge_pending(built.clone(), Some(&prev), &still);
        assert_eq!(
            out["late"].url, prev["late"].url,
            "a dep registered mid-rerun keeps its provisional entry"
        );
        assert_eq!(out["early"].file_hash, "bb", "bundled entries win");
        assert!(
            !merge_pending(built, None, &still).contains_key("late"),
            "nothing to carry before the first commit"
        );
    }

    #[test]
    fn browser_hash_tracks_the_discovered_set() {
        let set = |deps: &[&str]| -> std::collections::BTreeSet<String> {
            deps.iter().map(|d| d.to_string()).collect()
        };
        let base = browser_hash("hash", "s1", set(&[]).iter());
        let one = browser_hash("hash", "s1", set(&["lodash"]).iter());
        let two = browser_hash("hash", "s1", set(&["lodash", "dayjs"]).iter());
        assert_eq!(base.len(), 8);
        assert_ne!(base, one, "a discovered dep bumps the version");
        assert_ne!(one, two);
        // The set is sorted: registration order cannot change the hash.
        assert_eq!(
            two,
            browser_hash("hash", "s1", set(&["dayjs", "lodash"]).iter())
        );
        // Another epoch never mints the same URL.
        assert_ne!(base, browser_hash("hash", "s2", set(&[]).iter()));
        assert_ne!(
            two,
            browser_hash("hash", "s2", set(&["lodash", "dayjs"]).iter())
        );
    }

    #[test]
    fn manifest_round_trips_per_dep_versions_and_file_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let deps = dir.path().join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(deps.join("react.js"), "export default 1;").unwrap();
        std::fs::write(deps.join("latedep.mjs"), "export default 2;").unwrap();
        let mut map = DepMap::new();
        map.insert(
            "react".into(),
            DepMeta {
                file: "react.js".into(),
                needs_interop: false,
                url: dep_url("react.js", "11111111"),
                file_hash: "aaaa".into(),
            },
        );
        map.insert(
            "latedep".into(),
            DepMeta {
                file: "latedep.mjs".into(),
                needs_interop: true,
                url: dep_url("latedep.mjs", "22222222"),
                file_hash: "bbbb".into(),
            },
        );
        let discovered = ["latedep".to_string()];
        write_manifest(&deps, "abc", "11111111", discovered.iter(), &map);
        let m = load_manifest(&deps, "abc").expect("round trip");
        assert_eq!(m.browser_hash, "11111111");
        assert_eq!(m.map["react"].url, "/@oj-deps/react.js?v=11111111");
        assert_eq!(m.map["latedep"].url, "/@oj-deps/latedep.mjs?v=22222222");
        assert_eq!(m.map["latedep"].file_hash, "bbbb");
        assert!(m.map["latedep"].needs_interop);
        assert_eq!(
            m.discovered.iter().cloned().collect::<Vec<_>>(),
            ["latedep"]
        );
    }

    #[test]
    fn exclude_list_matches_deps_and_their_subpaths() {
        let list = vec!["lodash".to_string(), "@scope/pkg".to_string()];
        assert!(module_list_contains(&list, "lodash"));
        assert!(module_list_contains(&list, "lodash/debounce"));
        assert!(module_list_contains(&list, "@scope/pkg/sub"));
        assert!(!module_list_contains(&list, "lodash-es"));
    }

    #[test]
    fn needs_interop_defaults_to_true_when_the_optimizer_does_not_say() {
        // A manifest without the key: oj's writer and Vite's always set it,
        // and Vite's reader works it out from the entry's source when it is
        // missing. Flagged, the dep is imported by its `default`, which a
        // CommonJS dep's pre-bundle has; an ES dep's may not.
        let v: serde_json::Value = serde_json::from_str(r#"{"dep":{"file":"dep.js"}}"#).unwrap();
        let map = parse_metadata(&v, "0123456789abcdef").unwrap();
        assert!(map["dep"].needs_interop);
    }

    #[test]
    fn vite_flat_ids_match_the_optimizers_file_names() {
        // The stems of Vite's own deps dir (`_metadata.json` of a Vite run).
        for (dep, flat) in [
            ("react", "react"),
            ("react-dom/client", "react-dom_client"),
            ("react/jsx-dev-runtime", "react_jsx-dev-runtime"),
            ("@tanstack/react-query", "@tanstack_react-query"),
            ("@radix-ui/react-dialog", "@radix-ui_react-dialog"),
            ("lodash.merge", "lodash__merge"),
            ("lodash_es", "lodash___es"),
            ("deep-requires/sub", "deep-requires_sub"),
            (
                "@tanstack/react-router > @tanstack/react-store",
                "@tanstack_react-router_n_@tanstack_react-store",
            ),
            ("pkg/a:b", "pkg_a_03a_b"),
        ] {
            assert_eq!(vite_flat_id(dep), flat, "{dep}");
        }
    }

    #[test]
    fn the_vite_deps_url_prefix_follows_the_cache_dir() {
        let root = Path::new("/work/app");
        assert_eq!(
            vite_deps_url_prefix(root, &root.join("node_modules/.vite")),
            "/node_modules/.vite/deps/"
        );
        assert_eq!(
            vite_deps_url_prefix(root, &root.join(".cache/vite")),
            "/.cache/vite/deps/"
        );
        // Outside the root (the manifest above it owns the cache): Vite's
        // `/@fs/` form of the absolute path.
        assert_eq!(
            vite_deps_url_prefix(root, Path::new("/work/node_modules/.vite")),
            "/@fs/work/node_modules/.vite/deps/"
        );
    }

    #[test]
    fn a_flat_id_decodes_to_the_deps_it_can_name() {
        assert_eq!(vite_flat_candidates("react"), ["react"]);
        assert_eq!(
            vite_flat_candidates("react-dom_client"),
            ["react-dom/client"]
        );
        assert_eq!(
            vite_flat_candidates("@tanstack_react-query"),
            ["@tanstack/react-query"]
        );
        assert_eq!(vite_flat_candidates("lodash__merge"), ["lodash.merge"]);
        // Ambiguous: every reading that flattens back and reads as a
        // specifier, the single-character spends first.
        let under = vite_flat_candidates("lodash___es");
        assert_eq!(under, ["lodash./es", "lodash_es"], "{under:?}");
        // A nested id's stem reads as a deep path, which resolution rejects.
        assert_eq!(vite_flat_candidates("a_n_b"), ["a/n/b"]);
        assert!(vite_flat_candidates("_leading").is_empty());
    }

    #[test]
    fn dep_urls_carry_the_short_prebundle_version() {
        // Vite stamps `?v=<browserHash>` (8 hex chars) on every optimized dep URL
        // so the immutable response can never outlive the prebundle it came from.
        let v: serde_json::Value =
            serde_json::from_str(r#"{"react":{"file":"react.js","needsInterop":false}}"#).unwrap();
        let map = parse_metadata(&v, "0123456789abcdef0123").unwrap();
        assert_eq!(map["react"].url, "/@oj-deps/react.js?v=01234567");
        assert_eq!(map["react"].file, "react.js");
        assert_eq!(
            dep_url("x.js", ""),
            "/@oj-deps/x.js",
            "no version, no query"
        );
        // A different prebundle hash is a different URL.
        let other = parse_metadata(&v, "fedcba9876543210").unwrap();
        assert_ne!(other["react"].url, map["react"].url);
    }

    #[test]
    fn chunk_imports_of_an_entry_carry_that_entrys_own_url() {
        let meta = |file: &str, version: &str| DepMeta {
            file: file.into(),
            needs_interop: false,
            url: dep_url(file, version),
            file_hash: String::new(),
        };
        let map: DepMap = [
            (
                "@tiptap/pm/gapcursor",
                meta("tiptap_pm_gapcursor.mjs", "aaaa1111"),
            ),
            ("late", meta("late.mjs", "bbbb2222")),
            ("react", meta("react__oj_named.mjs", "aaaa1111")),
        ]
        .into_iter()
        .map(|(dep, meta)| (dep.to_string(), meta))
        .collect();
        let chunk = concat!(
            "import { a } from \"./dist-B4TcxAGx.mjs\";\n",
            "import { gapCursor } from \"./tiptap_pm_gapcursor.mjs\";\n",
            "const late = () => import(\"./late.mjs\");\n",
            "export { a, gapCursor, late };\n",
        );
        assert_eq!(
            linked_entry_imports(&map, "dist-C0ffee00.mjs", chunk.as_bytes()).as_deref(),
            Some(concat!(
                "import { a } from \"./dist-B4TcxAGx.mjs\";\n",
                "import { gapCursor } from \"./tiptap_pm_gapcursor.mjs?v=aaaa1111\";\n",
                "const late = () => import(\"./late.mjs?v=bbbb2222\");\n",
                "export { a, gapCursor, late };\n",
            )),
            "each entry gets its own version; chunks stay unversioned"
        );
        let facade = "import __m from \"./react.mjs\";\nexport default __m;\n";
        assert!(
            linked_entry_imports(&map, "react__oj_named.mjs", facade.as_bytes()).is_none(),
            "the bundle behind a named-export facade is not an entry"
        );
        let unversioned: DepMap = [(
            "@tiptap/pm/gapcursor".to_string(),
            meta("tiptap_pm_gapcursor.mjs", ""),
        )]
        .into_iter()
        .collect();
        assert!(
            linked_entry_imports(&unversioned, "dist-C0ffee00.mjs", chunk.as_bytes()).is_none(),
            "an unversioned entry URL is the relative one already"
        );
    }

    #[test]
    fn link_memo_serves_hits_and_invalidates_on_map_or_source_change() {
        let map_with = |version: &str| -> DepMap {
            [(
                "cursor".to_string(),
                DepMeta {
                    file: "cursor.mjs".into(),
                    needs_interop: false,
                    url: dep_url("cursor.mjs", version),
                    file_hash: String::new(),
                },
            )]
            .into_iter()
            .collect()
        };
        let map = map_with("aaaa1111");
        let chunk = b"import { c } from \"./cursor.mjs\";\nexport { c };\n".to_vec();
        let memo = LinkMemo::default();

        let first = memo.link(&map, "dist-C0ffee00.mjs", chunk.clone());
        assert!(std::str::from_utf8(&first).unwrap().contains("?v=aaaa1111"));

        // A hit applies the MEMOIZED edits: seed sentinel edits under the
        // same (generation, name, source hash) and the next call must splice
        // them, proving no re-parse happens on the hot path.
        let sentinel_edits = oj_compiler::specifier_edits(
            std::str::from_utf8(&chunk).unwrap(),
            Path::new("dist-C0ffee00.mjs"),
            |_| Some("./SENTINEL".to_string()),
        )
        .unwrap();
        memo.0.lock().unwrap().files.insert(
            "dist-C0ffee00.mjs".into(),
            LinkedFile {
                src_hash: blake3::hash(&chunk),
                edits: Some(Arc::new(sentinel_edits)),
            },
        );
        let hit = memo.link(&map, "dist-C0ffee00.mjs", chunk.clone());
        assert!(
            std::str::from_utf8(&hit).unwrap().contains("./SENTINEL"),
            "a hit must splice the memoized edits, not re-derive them"
        );

        // Changed source bytes under the same map: the sentinel edits must
        // NOT answer (their spans belong to other bytes); the rewrite
        // recomputes (the pre-commit write window).
        let edited =
            b"import { c } from \"./cursor.mjs\";\nexport const x = 1;\nexport { c };\n".to_vec();
        let recomputed = memo.link(&map, "dist-C0ffee00.mjs", edited);
        let recomputed = std::str::from_utf8(&recomputed).unwrap();
        assert!(recomputed.contains("?v=aaaa1111") && !recomputed.contains("SENTINEL"));

        // A commit (same entry, moved version) is a new generation: the old
        // generation's names are dropped whole, not retained.
        let moved = memo.link(&map_with("bbbb2222"), "other-chunk.mjs", chunk.clone());
        assert!(std::str::from_utf8(&moved).unwrap().contains("?v=bbbb2222"));
        let state = memo.0.lock().unwrap();
        assert!(
            !state.files.contains_key("dist-C0ffee00.mjs"),
            "a new generation drops the previous generation's entries"
        );
        drop(state);

        // A file linking no entry is memoized as a negative: served back
        // unchanged, remembered as None.
        let plain = b"export const n = 1;\n".to_vec();
        assert_eq!(
            memo.link(&map_with("bbbb2222"), "dist-B4TcxAGx.mjs", plain.clone()),
            plain
        );
        assert!(
            memo.0.lock().unwrap().files["dist-B4TcxAGx.mjs"]
                .edits
                .is_none(),
            "a no-rewrite file is memoized, not re-scanned per request"
        );
    }

    #[tokio::test]
    async fn a_disabled_optimizer_is_ready_immediately_and_empty() {
        let deps = OptimizedDeps::disabled();
        assert!(deps.ready().await.is_empty());
        assert_eq!(deps.dir(), Path::new(""));
    }

    // The engine-run pre-bundle itself lives in tests/optimize_prebundle.rs:
    // rolldown is a napi addon, and only integration-test binaries get the
    // exported-symbols link flag from build.rs.

    #[test]
    fn discovery_is_on_unless_no_discovery_is_set() {
        assert!(effective_auto_discover(None));
        assert!(effective_auto_discover(Some(false)));
        assert!(!effective_auto_discover(Some(true)));
        let dir = project(&[("package.json", r#"{"name":"app"}"#)]);
        let key = |no_discovery| {
            lockfile_hash(
                dir.path(),
                "v",
                &OptimizeInput {
                    no_discovery,
                    ..Default::default()
                },
            )
        };
        assert_eq!(
            key(None),
            key(Some(false)),
            "unset is the discovering default"
        );
        assert_ne!(
            key(None),
            key(Some(true)),
            "noDiscovery is its own prebundle"
        );
    }

    #[test]
    fn resolve_settings_change_the_prebundle_hash() {
        let dir = std::env::temp_dir().join(format!("oj-opt-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = OptimizeInput {
            include: vec!["dep".into()],
            conditions: vec!["browser".into(), "import".into()],
            ..Default::default()
        };
        let mut with_dev = base.clone();
        with_dev.conditions.push("development".into());
        let mut fields = base.clone();
        fields.main_fields = vec!["main".into()];
        let mut links = base.clone();
        links.preserve_symlinks = true;
        let h = |i: &OptimizeInput| lockfile_hash(&dir, "v", i);
        assert_ne!(h(&base), h(&with_dev));
        assert_ne!(h(&base), h(&fields));
        assert_ne!(h(&base), h(&links));
        assert_eq!(h(&base), h(&base.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn meta(file: &str, needs_interop: bool) -> DepMeta {
        DepMeta {
            file: file.into(),
            needs_interop,
            url: dep_url(file, "00000000"),
            file_hash: String::new(),
        }
    }

    /// The bytes `file` serves under a `ledgered_deps(dir)` optimizer.
    fn bundled_bytes(dir: &Path, file: &str, bytes: &str) {
        let deps = dir.join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(deps.join(file), bytes).unwrap();
    }

    /// A test optimizer whose ledger lives in `dir`.
    fn ledgered_deps(dir: &Path) -> OptimizedDeps {
        let mut deps = test_deps(true, vec![]);
        let r = Arc::get_mut(deps.rerun.as_mut().unwrap()).unwrap();
        r.ledger = DepLedger::open(dir.to_path_buf(), dir.join("deps"));
        r.epoch = String::new();
        deps
    }

    // Every worktree on one store records what a URL serves, at once: the
    // first record wins for everyone, the rest see the disagreement, and no
    // temp file of a loser is left behind.
    #[test]
    fn racing_records_of_one_url_pick_one_hash_for_everyone() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = DepLedger::open(dir.path().join("l"), dir.path().join("deps")).unwrap();
        let hashes: Vec<String> = (0..32).map(|i| format!("{i:04x}")).collect();
        let won: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for hash in &hashes {
                let (ledger, won) = (&ledger, &won);
                s.spawn(move || {
                    if ledger.agrees("v1", "react.mjs", hash) {
                        won.lock().unwrap().push(hash.clone());
                    }
                });
            }
        });
        let won = won.into_inner().unwrap();
        assert_eq!(won.len(), 1, "one record per URL and version: {won:?}");
        assert!(ledger.agrees("v1", "react.mjs", &won[0]));
        for hash in hashes.iter().filter(|h| **h != won[0]) {
            assert!(!ledger.agrees("v1", "react.mjs", hash), "{hash} agreed too");
        }
        // Another process on the same ledger sees the same record.
        let again = DepLedger::open(dir.path().join("l"), dir.path().join("deps")).unwrap();
        assert!(again.agrees("v1", "react.mjs", &won[0]));
        let leftovers: Vec<String> = std::fs::read_dir(dir.path().join("l/v1"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn the_ledger_holds_each_url_to_its_first_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = DepLedger::open(dir.path().join("l"), dir.path().join("deps")).unwrap();
        assert!(
            ledger.agrees("v1", "react.mjs", "aaaa"),
            "first sight records"
        );
        assert!(ledger.agrees("v1", "react.mjs", "aaaa"), "same bytes agree");
        assert!(
            !ledger.agrees("v1", "react.mjs", "bbbb"),
            "other bytes do not"
        );
        assert!(ledger.agrees("v2", "react.mjs", "bbbb"), "per version");
        assert!(ledger.agrees("v1", "zod.mjs", "bbbb"), "per file");
        let again = DepLedger::open(dir.path().join("l"), dir.path().join("deps")).unwrap();
        assert!(
            !again.agrees("v1", "react.mjs", "bbbb"),
            "a record lives as long as the ledger"
        );
    }

    // Two sessions on one ledger (a restart, another worktree on the same
    // store) bundling the same bytes mint the same URLs: nothing reloads, and
    // a compile keyed on the version is shared.
    #[test]
    fn same_bytes_keep_their_url_across_sessions_on_one_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let versions: Vec<String> = (0..2)
            .map(|_| {
                let deps = ledgered_deps(dir.path());
                let r = deps.rerun.as_ref().unwrap();
                let v = browser_hash(&r.hash, &r.epoch, std::iter::empty());
                *r.browser_version.write().unwrap() = v.clone();
                let mut plan: DepMap = [("react".to_string(), meta("react.mjs", true))].into();
                plan.get_mut("react").unwrap().url = dep_url("react.mjs", &v);
                let mut bundled = plan.clone();
                bundled.get_mut("react").unwrap().file_hash = "abc".into();
                bundled_bytes(dir.path(), "react.mjs", "the same bytes");
                commit_initial(r, bundled, Some(plan), |_, _| {});
                assert_eq!(
                    deps.browser_version(),
                    v,
                    "a plan the bundle confirms keeps its version"
                );
                deps.meta_now("react").unwrap().url
            })
            .collect();
        assert_eq!(versions[0], versions[1]);
    }

    // Two stores (two ledgers: two machines, or a fresh sandbox and a
    // substituter) that bundled one plan commit the same URLs, so the
    // compiles keyed on them are one entry everywhere. Other bytes under a
    // URL a ledger recorded are that ledger's re-mint (see below).
    #[test]
    fn two_ledgers_commit_one_url_for_one_plan() {
        let commit = |dir: &Path, dep: &str| {
            let deps = ledgered_deps(dir);
            let r = deps.rerun.as_ref().unwrap();
            let v = browser_hash(&r.hash, &r.epoch, std::iter::empty());
            *r.browser_version.write().unwrap() = v.clone();
            let file = format!("{dep}.mjs");
            let mut plan: DepMap = [(dep.to_string(), meta(&file, true))].into();
            plan.get_mut(dep).unwrap().url = dep_url(&file, &v);
            let mut bundled = plan.clone();
            bundled.get_mut(dep).unwrap().file_hash = "abc".into();
            bundled_bytes(dir, &file, "the same bytes");
            commit_initial(r, bundled, Some(plan), |_, _| {});
            deps.meta_now(dep).unwrap().url
        };
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let url_a = commit(a.path(), "react");
        let url_b = commit(b.path(), "react");
        assert_eq!(url_a, url_b, "one plan, one URL on every store");
    }

    // Vite's sessionTimestamp guarantee, kept by the ledger: other bytes
    // under a URL an earlier session served (a cleared pre-bundle over an
    // edited node_modules) move every URL to a version of the new bytes, and
    // the page reloads.
    #[test]
    fn other_bytes_under_a_served_url_remint_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let commit = |file_hash: &str| {
            let deps = ledgered_deps(dir.path());
            let r = deps.rerun.as_ref().unwrap();
            let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = Arc::clone(&reloads);
            let _ = r.on_commit.set(Box::new(move |_| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            let v = browser_hash(&r.hash, &r.epoch, std::iter::empty());
            *r.browser_version.write().unwrap() = v.clone();
            let mut plan: DepMap = [("react".to_string(), meta("react.mjs", true))].into();
            plan.get_mut("react").unwrap().url = dep_url("react.mjs", &v);
            let mut bundled = plan.clone();
            bundled.get_mut("react").unwrap().file_hash = "same-name-hash".into();
            bundled_bytes(dir.path(), "react.mjs", file_hash);
            let mut persisted = String::new();
            commit_initial(r, bundled, Some(plan), |_, version| {
                persisted = version.to_string();
            });
            let url = deps.meta_now("react").unwrap().url;
            (
                v,
                url,
                persisted,
                reloads.load(std::sync::atomic::Ordering::SeqCst),
            )
        };
        let (v, first, _, first_reloads) = commit("aaaa");
        assert_eq!(
            first,
            dep_url("react.mjs", &v),
            "a confirmed plan keeps its version"
        );
        assert_eq!(first_reloads, 0, "and nothing reloads");
        let (_, second, persisted, reloads) = commit("bbbb");
        assert_ne!(second, first, "a served URL never names other bytes");
        assert_eq!(
            second,
            dep_url("react.mjs", &persisted),
            "the manifest gets the new version"
        );
        assert_eq!(reloads, 1, "modules compiled against the old URL reload");
        // The re-minted version is the new bytes': a third session with them
        // lands on it without another re-mint.
        let (_, third, _, _) = commit("bbbb");
        assert_eq!(third, second);
    }

    // The bundle confirming the plan commits quietly: the planned deps stop
    // pending, a dep a compile discovered meanwhile keeps its provisional
    // entry for its rerun, and nothing reloads.
    #[test]
    fn a_confirmed_plan_commits_without_a_reload_and_keeps_discoveries() {
        let deps = test_deps(true, vec![]);
        let r = deps.rerun.as_ref().unwrap();
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&reloads);
        let _ = r.on_commit.set(Box::new(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let plan: DepMap = [("react".to_string(), meta("react.mjs", true))].into();
        r.pending.lock().unwrap().insert("react".into());
        r.pending.lock().unwrap().insert("late".into());
        r.discovered
            .lock()
            .unwrap()
            .insert("late".into(), meta("late.mjs", false));

        let mut bundled = plan.clone();
        bundled.get_mut("react").unwrap().file_hash = "abc".into();
        commit_initial(r, bundled, Some(plan), |_, _| {});

        assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 0);
        let pending = r.pending.lock().unwrap().clone();
        assert!(
            !pending.contains("react"),
            "the planned dep no longer waits"
        );
        assert!(
            pending.contains("late"),
            "the discovered dep still waits for its rerun"
        );
        let map = deps
            .meta_now("late")
            .expect("the discovery survived the commit");
        assert_eq!(map.file, "late.mjs");
        assert_eq!(deps.meta_now("react").unwrap().file_hash, "abc");
        assert_eq!(
            deps.browser_version(),
            "00000000",
            "a confirmed plan keeps the version its URLs were served under"
        );
    }

    // A bundle that disagrees with the plan (interop, file, a dep more or
    // less, or no bundle at all) reloads: modules compiled against the plan
    // carry the wrong rewrites.
    #[test]
    fn a_plan_the_bundle_contradicts_reloads() {
        let plan: DepMap = [
            ("react".to_string(), meta("react.mjs", true)),
            ("zod".to_string(), meta("zod.mjs", false)),
        ]
        .into();
        let mut interop = plan.clone();
        interop.get_mut("zod").unwrap().needs_interop = true;
        let mut file = plan.clone();
        file.get_mut("react").unwrap().file = "react__oj_named.mjs".into();
        let mut fewer = plan.clone();
        fewer.remove("zod");
        let mut more = plan.clone();
        more.insert("dayjs".into(), meta("dayjs.mjs", true));
        for (label, bundled) in [
            ("interop", interop),
            ("file", file),
            ("fewer", fewer),
            ("more", more),
            ("none", DepMap::new()),
        ] {
            let deps = test_deps(true, vec![]);
            let r = deps.rerun.as_ref().unwrap();
            let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = Arc::clone(&reloads);
            let _ = r.on_commit.set(Box::new(move |_| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            r.pending.lock().unwrap().extend(plan.keys().cloned());
            commit_initial(r, bundled, Some(plan.clone()), |_, _| {});
            assert_eq!(
                reloads.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{label} reloads"
            );
            assert!(
                r.pending.lock().unwrap().is_empty(),
                "{label} releases the waits"
            );
            let version = deps.browser_version();
            assert_ne!(version, "00000000", "{label} moves to a new version");
            let map = r.tx.borrow().clone().unwrap();
            assert!(
                map.values()
                    .all(|m| m.url.ends_with(&format!("?v={version}"))),
                "{label} restamps every URL"
            );
        }
    }

    // Vite's holdUntilCrawlEnd + scannerMissedDeps: a dep the crawl found that
    // the scan's plan lacks joins the initial pre-bundle. Folded into the
    // plan, a bundle that confirms both commits with no reload, every entry
    // keeps the URL it was served under (the missed dep its registration
    // version), and nothing is left pending for a rerun.

    #[test]
    fn a_dep_the_scanner_missed_joins_the_initial_commit_quietly() {
        let deps = test_deps(true, vec![]);
        let r = deps.rerun.as_ref().unwrap();
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&reloads);
        let _ = r.on_commit.set(Box::new(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let mut plan: DepMap = [("react".to_string(), meta("react.mjs", true))].into();
        r.tx.send(Some(Arc::new(plan.clone()))).unwrap();
        r.pending.lock().unwrap().insert("react".into());
        let late = deps.register_missing("late", false).expect("registers");
        assert_ne!(url_version(&late.url), "00000000");

        let missed = scanner_missed(r, &plan);
        assert_eq!(missed.keys().collect::<Vec<_>>(), ["late"]);
        plan.extend(missed);
        let mut bundled: DepMap = [
            ("react".to_string(), meta("react.mjs", true)),
            ("late".to_string(), meta("late.mjs", false)),
        ]
        .into();
        for m in bundled.values_mut() {
            m.file_hash = "h".into();
        }
        commit_initial(r, bundled, Some(plan), |_, _| {});

        assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            r.pending.lock().unwrap().is_empty(),
            "nothing left for a rerun"
        );
        assert_eq!(deps.meta_now("late").unwrap().url, late.url);
        assert_eq!(
            deps.meta_now("react").unwrap().url,
            dep_url("react.mjs", "00000000")
        );
        assert_eq!(deps.meta_now("late").unwrap().file_hash, "h");
    }

    // Vite's `scanProcessing`: pending until the scan's planned map is out,
    // settled from then on, and never pending with no optimizer.
    #[test]
    fn the_scan_is_pending_until_its_plan_is_published() {
        let deps = test_deps(true, vec![]);
        let r = deps.rerun.as_ref().unwrap();
        r.tx.send(None).unwrap();
        assert!(deps.scan_pending());
        let plan: DepMap = [("react".to_string(), meta("react.mjs", true))].into();
        r.tx.send(Some(Arc::new(plan))).unwrap();
        assert!(!deps.scan_pending());
        assert!(!OptimizedDeps::disabled().scan_pending());
    }

    // Vite's optimizedDepsPlugin.load: a request held on a dep's processing
    // is served once the commit lands, whether the bundle confirmed the plan
    // or contradicted it and moved every version (Vite's check after the
    // await reads the discovered info its commit updated in place, so the
    // two agree). The contradicted plan reloads the page, but the import
    // that waited gets its bundle first.
    #[tokio::test]
    async fn a_request_held_across_the_initial_commit_is_served_on_either_outcome() {
        for confirmed in [true, false] {
            let deps = test_deps(true, vec![]);
            let r = deps.rerun.as_ref().unwrap();
            let plan: DepMap = [("zod".to_string(), meta("zod.mjs", false))].into();
            r.tx.send(Some(Arc::new(plan.clone()))).unwrap();
            r.pending.lock().unwrap().insert("zod".into());
            let held = {
                let rx = deps.rx.clone();
                let rerun = deps.rerun.clone();
                tokio::spawn(async move {
                    let deps = OptimizedDeps {
                        rx,
                        dir: PathBuf::new(),
                        version: "00000000".into(),
                        rerun,
                        link_memo: LinkMemo::default(),
                    };
                    matches!(
                        deps.await_dep("zod.mjs", Some("00000000")).await,
                        DepServe::Ready
                    )
                })
            };
            tokio::task::yield_now().await;
            assert!(!held.is_finished(), "a pending dep's request waits");
            let mut bundled = plan.clone();
            bundled.get_mut("zod").unwrap().needs_interop = !confirmed;
            commit_initial(r, bundled, Some(plan), |_, _| {});
            assert!(held.await.unwrap(), "served; confirmed: {confirmed}");
            let committed = deps.rx.borrow().clone().unwrap();
            assert_eq!(
                url_version(&committed["zod"].url) == "00000000",
                confirmed,
                "a contradicted plan moves the version"
            );
        }
    }

    // Vite checks the request's browserHash against the dep's before the
    // await: a request under another version is outdated at once, for a
    // pending dep as for a committed entry; the entry's own version and an
    // unversioned request serve.
    #[tokio::test]
    async fn a_request_under_another_version_is_outdated_pending_or_committed() {
        let deps = test_deps(true, vec![]);
        let r = deps.rerun.as_ref().unwrap();
        let plan: DepMap = [("zod".to_string(), meta("zod.mjs", false))].into();
        r.tx.send(Some(Arc::new(plan))).unwrap();
        r.pending.lock().unwrap().insert("zod".into());
        assert!(matches!(
            deps.await_dep("zod.mjs", Some("deadbeef")).await,
            DepServe::Outdated
        ));
        r.pending.lock().unwrap().clear();
        assert!(matches!(
            deps.await_dep("zod.mjs", Some("deadbeef")).await,
            DepServe::Outdated
        ));
        assert!(matches!(
            deps.await_dep("zod.mjs", Some("00000000")).await,
            DepServe::Ready
        ));
        assert!(matches!(
            deps.await_dep("zod.mjs", None).await,
            DepServe::Ready
        ));
    }

    // The hold ends with the crawl, never before it; with no crawl signal
    // (no dev server) there is nothing to hold for.
    #[tokio::test]
    async fn the_initial_commit_holds_until_the_crawl_ends() {
        let deps = test_deps(true, vec![]);
        let r = Arc::clone(deps.rerun.as_ref().unwrap());
        hold_for_crawl_end(&r).await;

        let (crawl_tx, crawl_rx) = watch::channel(false);
        deps.set_crawl_end(crawl_rx);
        let hold = {
            let r = Arc::clone(&r);
            tokio::spawn(async move { hold_for_crawl_end(&r).await })
        };
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!hold.is_finished(), "held while the crawl runs");
        crawl_tx.send(true).unwrap();
        hold.await.unwrap();
    }

    // Vite's scanProcessing: before the scan, a compile waits for a map; the
    // published plan releases it, while the planned dep's own request still
    // waits for the bundle's commit.
    #[tokio::test]
    async fn the_plan_releases_compiles_but_not_dep_requests() {
        let (tx, rx) = watch::channel(None);
        let (wake, _wake_rx) = tokio::sync::mpsc::unbounded_channel();
        let rerun = Arc::new(RerunState {
            hash: "testhash".into(),
            epoch: session_timestamp(),
            ledger: None,
            tx,
            discovered: Default::default(),
            pending: Default::default(),
            wake,
            browser_version: std::sync::RwLock::new("00000000".into()),
            failed: Default::default(),
            dead: Default::default(),
            exclude: vec![],
            discovery: true,
            on_commit: std::sync::OnceLock::new(),
            crawl_end: std::sync::OnceLock::new(),
        });
        let deps = Arc::new(OptimizedDeps {
            rx,
            dir: PathBuf::new(),
            version: "00000000".into(),
            rerun: Some(Arc::clone(&rerun)),
            link_memo: LinkMemo::default(),
        });
        let compile = {
            let deps = Arc::clone(&deps);
            tokio::spawn(async move { deps.ready().await })
        };
        tokio::task::yield_now().await;
        assert!(!compile.is_finished(), "a compile waits for the scan");

        let plan: DepMap = [("zod".to_string(), meta("zod.mjs", false))].into();
        publish_plan(&rerun, plan.clone());
        let map = compile.await.unwrap();
        assert_eq!(
            map.get("zod").map(|m| m.url.as_str()),
            Some("/@oj-deps/zod.mjs?v=00000000")
        );

        let request = {
            let deps = Arc::clone(&deps);
            tokio::spawn(async move { deps.await_dep("zod.mjs", Some("00000000")).await })
        };
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            !request.is_finished(),
            "the dep's request waits for the bundle"
        );
        // The manifest lands before the commit releases the request.
        commit_initial(&rerun, plan.clone(), Some(plan), |map, _| {
            assert!(map.contains_key("zod"));
            assert!(
                rerun.pending.lock().unwrap().contains("zod"),
                "persisted while the dep's requests are still held"
            );
        });
        assert!(matches!(request.await.unwrap(), DepServe::Ready));
    }
}

#[cfg(test)]
mod relocatable_key_tests {
    use super::*;

    // A plugin hands the optimizer absolute entries (a Start plugin's client
    // entry under the app root): two checkouts of one app must still key one
    // prebundle, or every dep version, and every module compiled against it,
    // is this checkout's alone. A name or a glob is hashed as written.
    #[test]
    fn absolute_entries_under_two_roots_key_one_prebundle() {
        let make = || {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package.json"), r#"{"name":"app"}"#).unwrap();
            dir
        };
        let (a, b) = (make(), make());
        let under = |root: &Path, rel: &[&str]| OptimizeInput {
            entries: rel
                .iter()
                .map(|r| root.join(r).to_string_lossy().into_owned())
                .collect(),
            build_inputs: vec![root.join("src/client.tsx").to_string_lossy().into_owned()],
            ..Default::default()
        };
        assert_eq!(
            lockfile_hash(a.path(), "v", &under(a.path(), &["src/main.tsx"])),
            lockfile_hash(b.path(), "v", &under(b.path(), &["src/main.tsx"])),
            "the same entries under two roots"
        );
        assert_ne!(
            lockfile_hash(a.path(), "v", &under(a.path(), &["src/main.tsx"])),
            lockfile_hash(a.path(), "v", &under(a.path(), &["src/other.tsx"])),
            "another entry is another key"
        );
        let glob = |g: &str| OptimizeInput {
            entries: vec![g.to_string()],
            ..Default::default()
        };
        assert_eq!(
            lockfile_hash(a.path(), "v", &glob("src/**/*.html")),
            lockfile_hash(b.path(), "v", &glob("src/**/*.html")),
            "a glob is the same key everywhere"
        );
    }
}
