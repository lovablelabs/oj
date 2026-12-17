use super::*;
use axum::http::HeaderValue;

// Rough fixed cost of one cache entry beyond its module payload: the MemoryEntry
// struct, the HashMap bucket, and the String header for the url.
pub(crate) const MEMORY_ENTRY_OVERHEAD: usize = 160;

pub(crate) struct MemoryEntry {
    key: oj_cache::ModuleKey,
    module: Arc<CachedModule>,
    /// The validator of what the module was last served as, when a request
    /// has asked since it was stored.
    served: Option<ServedBody>,
    bytes: usize,
    seq: u64,
}

/// The validator of the response a request for a compiled module got, kept
/// so the next request for the same body (a reload's revalidation of every
/// module of the page, answered 304) neither assembles nor hashes it again.
/// The body is not kept (see `serve_compiled_from`), so an entry's weight
/// does not move.
pub(crate) struct ServedBody {
    pub(crate) fingerprint: ServedFingerprint,
    pub(crate) etag: HeaderValue,
}

/// What a served body follows besides the module itself (see
/// `serve_compiled_from`): the request's query as it came (the HMR glue
/// names the url with its `t=`), whether a classic script asked (the runtime
/// env is then inline) and the generation of the runtime env's values, which
/// an inline copy carries.
#[derive(PartialEq, Eq)]
pub(crate) struct ServedFingerprint {
    pub(crate) query: Option<String>,
    pub(crate) classic: bool,
    pub(crate) env_generation: u64,
}

impl ServedFingerprint {
    fn matches(&self, query: Option<&str>, classic: bool, env_generation: u64) -> bool {
        self.query.as_deref() == query
            && self.classic == classic
            && self.env_generation == env_generation
    }
}

pub(crate) struct MemoryCache {
    map: HashMap<String, MemoryEntry>,
    total: usize,
    budget: usize,
    seq: u64,
}

impl MemoryCache {
    pub(crate) fn new(budget: usize) -> Self {
        MemoryCache {
            map: HashMap::new(),
            total: 0,
            budget,
            seq: 0,
        }
    }

    fn get(&mut self, url: &str, key: &oj_cache::ModuleKey) -> Option<Arc<CachedModule>> {
        self.seq += 1;
        let seq = self.seq;
        let entry = self.map.get_mut(url)?;
        if entry.key != *key {
            return None;
        }
        entry.seq = seq;
        Some(Arc::clone(&entry.module))
    }

    /// The validator of the body `url` was last served as, when it was built
    /// from `module` (the entry's, not one it has replaced since) under the
    /// same inputs.
    pub(crate) fn served(
        &self,
        url: &str,
        module: &Arc<CachedModule>,
        query: Option<&str>,
        classic: bool,
        env_generation: u64,
    ) -> Option<HeaderValue> {
        let entry = self.map.get(url)?;
        if !Arc::ptr_eq(&entry.module, module) {
            return None;
        }
        let served = entry.served.as_ref()?;
        served
            .fingerprint
            .matches(query, classic, env_generation)
            .then(|| served.etag.clone())
    }

    /// Keeps the validator of the body `url` was just served as, built from
    /// `module`; a module the entry no longer holds keeps nothing.
    pub(crate) fn set_served(&mut self, url: &str, module: &Arc<CachedModule>, served: ServedBody) {
        let Some(entry) = self.map.get_mut(url) else {
            return;
        };
        if Arc::ptr_eq(&entry.module, module) {
            entry.served = Some(served);
        }
    }

    /// The cached module whatever its validator, without an LRU bump: the
    /// diagnostics stack remap tolerates a slightly stale map better than
    /// none, and must never evict for a read.
    pub(crate) fn peek(&self, url: &str) -> Option<Arc<CachedModule>> {
        self.map.get(url).map(|e| Arc::clone(&e.module))
    }

    pub(crate) fn remove(&mut self, url: &str) {
        if let Some(old) = self.map.remove(url) {
            self.total -= old.bytes;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.total = 0;
    }

    /// (entries, accounted bytes, code bytes, map bytes): the footprint
    /// split behind /@oj/debug/mem.
    pub(crate) fn stats(&self) -> (usize, usize, usize, usize) {
        let mut code = 0;
        let mut map = 0;
        for e in self.map.values() {
            code += e.module.code.len();
            map += e.module.map_json.as_ref().map_or(0, String::len);
        }
        (self.map.len(), self.total, code, map)
    }

    fn put(&mut self, url: &str, key: &oj_cache::ModuleKey, module: &Arc<CachedModule>) {
        let bytes = module_weight(module) + url.len() + key.len() + MEMORY_ENTRY_OVERHEAD;
        self.seq += 1;
        let seq = self.seq;
        let entry = MemoryEntry {
            key: *key,
            module: Arc::clone(module),
            served: None,
            bytes,
            seq,
        };
        if let Some(old) = self.map.insert(url.to_string(), entry) {
            self.total -= old.bytes;
        }
        self.total += bytes;
        self.evict();
    }

    // Evict in one sorted pass down to a low-water mark (90% of budget) so the
    // hot get()/put() paths stay cheap and eviction runs rarely, not per-put.
    fn evict(&mut self) {
        if self.total <= self.budget {
            return;
        }
        let low = self.budget - self.budget / 10;
        let mut order: Vec<(u64, String)> = self
            .map
            .iter()
            .map(|(url, e)| (e.seq, url.clone()))
            .collect();
        order.sort_unstable_by_key(|(seq, _)| *seq);
        for (_, url) in order {
            if self.total <= low || self.map.len() <= 1 {
                break;
            }
            if let Some(e) = self.map.remove(&url) {
                self.total -= e.bytes;
            }
        }
    }
}

pub(crate) fn module_weight(module: &CachedModule) -> usize {
    fn strs(v: &[String]) -> usize {
        v.iter()
            .map(|s| s.len() + std::mem::size_of::<String>())
            .sum::<usize>()
    }
    fn pairs(v: &[(String, String)]) -> usize {
        v.iter()
            .map(|(a, b)| a.len() + b.len() + 2 * std::mem::size_of::<String>())
            .sum::<usize>()
    }
    module.code.len()
        + module.map_json.as_ref().map_or(0, String::len)
        + module.kind.len()
        + strs(&module.imports)
        + strs(&module.fs_allow)
        + strs(&module.watch_files)
        + pairs(&module.require_map)
        + pairs(&module.css_exports)
        + module
            .import_bindings
            .iter()
            .map(|(s, names)| s.len() + std::mem::size_of::<String>() + strs(names))
            .sum::<usize>()
        + module.hot.as_ref().map_or(0, |h| {
            strs(&h.deps) + h.accepted_exports.as_deref().map_or(0, strs)
        })
}

pub(crate) fn memory_cache_budget() -> usize {
    if let Some(mb) = oj_env::get().knobs.memory_cache_mb {
        return if mb == 0 {
            usize::MAX
        } else {
            mb.saturating_mul(1024 * 1024)
        };
    }
    // No explicit budget: scale to the container memory limit (density) if one is
    // visible, else a sane fixed default for a dev machine.
    let ceil = 256 * 1024 * 1024;
    let floor = 32 * 1024 * 1024;
    match detect_memory_limit() {
        Some(limit) => (limit / 8).clamp(floor, ceil),
        None => 128 * 1024 * 1024,
    }
}

// The cgroup memory ceiling (v2 then v1); None off-container or when unlimited.
pub(crate) fn detect_memory_limit() -> Option<usize> {
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/memory.max") {
        let t = s.trim();
        if t != "max" {
            if let Ok(v) = t.parse::<u64>() {
                return Some(v as usize);
            }
        }
    }
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes") {
        if let Ok(v) = s.trim().parse::<u64>() {
            if v < (1u64 << 62) {
                return Some(v as usize);
            }
        }
    }
    None
}

pub(crate) fn memory_get(
    state: &ServerState,
    url: &str,
    key: &oj_cache::ModuleKey,
) -> Option<Arc<CachedModule>> {
    state.memory.lock().unwrap().get(url, key)
}

pub(crate) fn memory_put(
    state: &ServerState,
    url: &str,
    key: &oj_cache::ModuleKey,
    module: &Arc<CachedModule>,
) {
    state.memory.lock().unwrap().put(url, key, module);
}

/// Caches a module compiled against the dep map of `deps_generation`, unless
/// a dep commit has since moved every optimized URL: the module names the old
/// URLs, and the commit has already cleared the cache. Returns whether it was
/// cached.
pub(crate) fn memory_put_unless_moved(
    state: &ServerState,
    url: &str,
    key: &oj_cache::ModuleKey,
    module: &Arc<CachedModule>,
    deps_generation: u64,
) -> bool {
    let mut memory = state.memory.lock().unwrap();
    let current = state
        .deps_generation
        .load(std::sync::atomic::Ordering::SeqCst)
        == deps_generation;
    if current {
        memory.put(url, key, module);
    }
    current
}
