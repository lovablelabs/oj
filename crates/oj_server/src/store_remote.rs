// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The client side of the oj store's wire (pulp P3): Metro's chain. The local
//! shared store is consulted first (PersistentCache); on a miss, the remote
//! substituter is read through and the entry is written back locally, so the
//! fleet's second sandbox pays one HTTP GET instead of a compile. Pushing is
//! separate and explicit: the dev server pushes only when `OJ_STORE_PUSH=1`
//! AND a token is set. Untrusted contexts hold read-only tokens and the
//! server's write-once entries bound what even a leaked write token can do.
//! A pushed entry carries the module's source map with `sourcesContent`, so
//! `OJ_STORE_PUSH` sends the app's own source to the substituter: push only
//! to one that is as private as the checkout.
//!
//! Trust at the consuming edge: a fetched entry is admitted only if its
//! stored form passes `CachedModule::is_relocatable` (a remote can never pin
//! this worktree into serving another checkout's paths) and only under the
//! key the CLIENT computed (a remote cannot choose which module its bytes
//! stand in for). Entry signing is designed (Nix narinfo model) but not yet
//! wired; until then the write token is the trust boundary.
//!
//! The remote is on the request path, so it is held to a budget: a fetch
//! that fails OR takes longer than [`SLOW_FETCH`] is a strike, three strikes
//! open the breaker, and an open breaker lets one probe through after
//! [`COOLDOWN`] to see whether the remote is back. A fetch runs inside a
//! request handler, which hyper drops when the browser goes away, so the
//! probe is a lease: dropped without a verdict it is given back, and one
//! older than the fetch timeout is treated as given back. At most
//! [`MAX_IN_FLIGHT`] fetches are on the wire at once; an eager crawl waits
//! its turn rather than opening a thousand connections. Pushes queue behind
//! a bound and are dropped, not waited for, when the queue is full or the
//! breaker is open.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oj_cache::CachedModule;

/// A connect that takes longer than this counts as a failure.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The most a whole fetch (headers and body) may take before it fails.
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// The most one push may take; the pusher is off the request path, so it
/// may be patient, but not forever.
pub(crate) const PUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// A fetch that answers, hit or miss, but slower than this is a strike: a
/// substituter that takes half a second per miss is slower than compiling.
pub(crate) const SLOW_FETCH: Duration = Duration::from_millis(500);
/// Consecutive strikes that open the breaker.
pub(crate) const TRIPS_AFTER: usize = 3;
/// How long an open breaker leaves the remote alone before one probe.
pub(crate) const COOLDOWN: Duration = Duration::from_secs(30);
/// Fetches on the wire at once; the rest wait for a slot (or return at once
/// while the breaker is open).
pub(crate) const MAX_IN_FLIGHT: usize = 16;
/// The push queue's bounds: entries waiting and the bytes they hold.
pub(crate) const PUSH_QUEUE_ENTRIES: usize = 256;
pub(crate) const PUSH_QUEUE_BYTES: usize = 64 * 1024 * 1024;
/// The largest entry body a fetch reads; the wire never stores a larger one.
pub(crate) const MAX_ENTRY_BYTES: usize = crate::store_server::MAX_AC_BYTES;

/// The knobs a test turns; production takes the constants.
#[derive(Clone, Copy)]
pub(crate) struct Tuning {
    pub cooldown: Duration,
    pub slow_fetch: Duration,
    /// A probe this old without a verdict no longer holds the slot.
    pub probe_expiry: Duration,
    pub queue_entries: usize,
    pub queue_bytes: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            cooldown: COOLDOWN,
            slow_fetch: SLOW_FETCH,
            probe_expiry: FETCH_TIMEOUT,
            queue_entries: PUSH_QUEUE_ENTRIES,
            queue_bytes: PUSH_QUEUE_BYTES,
        }
    }
}

/// The breaker: closed while the remote answers in budget, open after
/// [`TRIPS_AFTER`] strikes in a row, half-open (one probe in flight, started
/// at `probing`) once the cooldown has passed. The probe's outcome closes
/// or re-opens it; a probe dropped without one gives the slot back.
#[derive(Default)]
struct Breaker {
    strikes: usize,
    open_since: Option<Instant>,
    probing: Option<Instant>,
}

impl Breaker {
    /// Whether a probe holds the slot: one started, not concluded, and not
    /// older than `expiry` (a handler dropped mid-await and never reporting
    /// back must not hold the remote shut for the rest of the session).
    fn probe_live(&self, expiry: Duration) -> bool {
        self.probing.is_some_and(|since| since.elapsed() < expiry)
    }
}

/// A fetch's admission to the wire: whether it is the probe, and the
/// promise of a verdict. Dropped without one (hyper drops a handler's
/// future when the client disconnects), it gives the probe slot back.
struct Admission<'a> {
    store: &'a RemoteStore,
    probe: Option<Instant>,
    concluded: bool,
}

impl Admission<'_> {
    fn struck(mut self, why: &str) {
        self.concluded = true;
        self.store.struck(why, self.probe.is_some());
    }

    fn answered_in_budget(mut self) {
        self.concluded = true;
        self.store.answered_in_budget();
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if self.concluded {
            return;
        }
        if let Some(probe) = self.probe {
            let mut b = self.store.breaker.lock().unwrap_or_else(|e| e.into_inner());
            if b.probing == Some(probe) {
                b.probing = None;
            }
        }
    }
}

pub struct RemoteStore {
    base: String,
    token: Option<String>,
    push: bool,
    client: reqwest::Client,
    tuning: Tuning,
    breaker: Mutex<Breaker>,
    /// The fetch slots: [`MAX_IN_FLIGHT`] at once.
    in_flight: tokio::sync::Semaphore,
    /// Fire-and-forget pushes run on their own small thread to keep the
    /// cache writer thread off the network. The channel is bounded by
    /// entries; `queued_bytes` bounds it by size. An item is the module's
    /// label (its served url, for a person), the PUT url and the body.
    push_tx: std::sync::mpsc::SyncSender<(String, String, Vec<u8>)>,
    queued_bytes: AtomicUsize,
    /// Pushes queued and not yet answered, dropped or given up on.
    pending_pushes: AtomicUsize,
    /// Pushes that never left: queue full, or the breaker open. Logged once.
    dropped: AtomicUsize,
    drop_logged: AtomicBool,
    /// Pushes the substituter refused because it already held OTHER bytes
    /// under the key: a second compile of the same inputs that did not
    /// reproduce the first, seen from the wire. The first
    /// [`DIVERGENCES_KEPT`] are kept by label; the count keeps going.
    diverged: Mutex<Vec<Divergence>>,
    diverged_count: AtomicUsize,
}

/// A push that lost its key to other bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divergence {
    /// The module's served url.
    pub label: String,
    /// blake3 of the entry this server compiled.
    pub ours: String,
    /// blake3 of the entry the substituter holds.
    pub theirs: String,
}

/// Divergence records kept in memory; past this only the count grows.
pub const DIVERGENCES_KEPT: usize = 64;

impl RemoteStore {
    /// From `OJ_STORE_REMOTE` (+ `OJ_STORE_TOKEN`, `OJ_STORE_PUSH`): None
    /// when no remote is configured.
    pub fn from_env() -> Option<Arc<RemoteStore>> {
        let knobs = &oj_env::get().knobs;
        Self::connect(
            knobs.store_remote.as_deref()?,
            knobs.store_token.clone(),
            knobs.store_push,
        )
    }

    /// A client of the substituter at `base`, pushing when `push`.
    pub(crate) fn connect(
        base: &str,
        token: Option<String>,
        push: bool,
    ) -> Option<Arc<RemoteStore>> {
        Self::connect_with(base, token, push, Tuning::default())
    }

    pub(crate) fn connect_with(
        base: &str,
        token: Option<String>,
        push: bool,
        tuning: Tuning,
    ) -> Option<Arc<RemoteStore>> {
        let base = base.trim_end_matches('/').to_string();
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(FETCH_TIMEOUT)
            .build()
            .ok()?;
        let (push_tx, push_rx) =
            std::sync::mpsc::sync_channel::<(String, String, Vec<u8>)>(tuning.queue_entries);
        let store = Arc::new(RemoteStore {
            base,
            token,
            push,
            client,
            tuning,
            breaker: Mutex::new(Breaker::default()),
            in_flight: tokio::sync::Semaphore::new(MAX_IN_FLIGHT),
            push_tx,
            queued_bytes: AtomicUsize::new(0),
            pending_pushes: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            drop_logged: AtomicBool::new(false),
            diverged: Mutex::new(Vec::new()),
            diverged_count: AtomicUsize::new(0),
        });
        if store.push {
            let pusher = Arc::clone(&store);
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("push runtime");
                while let Ok((label, url, body)) = push_rx.recv() {
                    pusher.queued_bytes.fetch_sub(body.len(), Ordering::Relaxed);
                    // A remote that is not answering reads is not sent
                    // writes either: the queue drains instead of piling up
                    // behind a timeout per entry. (A look, not `tripped()`:
                    // the probe slot belongs to a fetch, which reports back.)
                    if pusher.held_open() {
                        pusher.drop_push();
                        pusher.pending_pushes.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    let ours = blake3::hash(&body).to_hex().to_string();
                    let req = pusher
                        .authed(pusher.client.put(&url))
                        .timeout(PUSH_TIMEOUT)
                        .body(body);
                    // Best-effort: errors only cost sharing. A 409 means
                    // someone else published this key first, which is
                    // success when they published the same bytes; the
                    // server says which bytes it holds, and other bytes
                    // under the same key are a finding (see `Divergence`).
                    let answer = rt.block_on(async { req.send().await });
                    if let Ok(resp) = answer {
                        if resp.status() == reqwest::StatusCode::CONFLICT {
                            let theirs = resp
                                .headers()
                                .get(crate::store_server::DIGEST_HEADER)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            if let Some(theirs) = theirs {
                                if theirs != ours {
                                    pusher.diverged(label, ours, theirs);
                                }
                            }
                        }
                    }
                    pusher.pending_pushes.fetch_sub(1, Ordering::AcqRel);
                }
            });
        }
        Some(store)
    }

    /// A push the substituter refused with other bytes under the key.
    fn diverged(&self, label: String, ours: String, theirs: String) {
        self.diverged_count.fetch_add(1, Ordering::Relaxed);
        let mut kept = self.diverged.lock().unwrap_or_else(|e| e.into_inner());
        if kept.iter().any(|d| d.label == label) {
            return;
        }
        eprintln!(
            "oj: store: {label}: {} already holds other bytes under this key (ours {}, theirs {}); \
a compile of the same inputs did not reproduce, and the first write stands",
            self.base,
            &ours[..ours.len().min(12)],
            &theirs[..theirs.len().min(12)]
        );
        if kept.len() < DIVERGENCES_KEPT {
            kept.push(Divergence {
                label,
                ours,
                theirs,
            });
        }
    }

    /// The pushes refused with other bytes under their key, by label, the
    /// first [`DIVERGENCES_KEPT`] of them.
    pub fn divergences(&self) -> Vec<Divergence> {
        self.diverged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Every push refused with other bytes under its key, repeats included.
    pub fn diverged_count(&self) -> usize {
        self.diverged_count.load(Ordering::Relaxed)
    }

    /// Resolves once every queued push has been answered, dropped or given
    /// up on, or after `within`; returns whether the queue drained.
    pub async fn flush(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while self.pending_pushes.load(Ordering::Acquire) > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }

    /// Whether the remote is left alone right now: the breaker is open and
    /// either the cooldown has not passed or a probe holds the slot. A look
    /// only; [`Self::admit`] takes the slot.
    pub(crate) fn tripped(&self) -> bool {
        let b = self.breaker.lock().unwrap_or_else(|e| e.into_inner());
        match b.open_since {
            None => false,
            Some(_) if b.probe_live(self.tuning.probe_expiry) => true,
            Some(since) => since.elapsed() < self.tuning.cooldown,
        }
    }

    /// A fetch's admission, or None while the remote is left alone. An
    /// open breaker whose cooldown has passed admits exactly one caller as
    /// the probe (until it concludes, is dropped, or expires), and its
    /// verdict decides for everyone else.
    fn admit(&self) -> Option<Admission<'_>> {
        let mut b = self.breaker.lock().unwrap_or_else(|e| e.into_inner());
        let probe = match b.open_since {
            None => None,
            Some(_) if b.probe_live(self.tuning.probe_expiry) => return None,
            Some(since) if since.elapsed() >= self.tuning.cooldown => {
                let now = Instant::now();
                b.probing = Some(now);
                Some(now)
            }
            Some(_) => return None,
        };
        Some(Admission {
            store: self,
            probe,
            concluded: false,
        })
    }

    /// Whether the breaker is open, without touching the probe.
    fn held_open(&self) -> bool {
        self.breaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .open_since
            .is_some()
    }

    /// A strike against the remote, by the probe or by an ordinary fetch.
    fn struck(&self, why: &str, probe: bool) {
        let mut b = self.breaker.lock().unwrap_or_else(|e| e.into_inner());
        if probe {
            // The probe failed: another cooldown, quietly.
            b.probing = None;
            b.open_since = Some(Instant::now());
            return;
        }
        if b.open_since.is_some() {
            // Admitted before the breaker opened, back after: it has nothing
            // to add, and must not take the probe's slot or its verdict.
            return;
        }
        b.strikes += 1;
        if b.strikes >= TRIPS_AFTER && b.open_since.is_none() {
            b.open_since = Some(Instant::now());
            eprintln!(
                "oj: store: {} {why} {TRIPS_AFTER} times; not asked again for {}s",
                self.base,
                self.tuning.cooldown.as_secs()
            );
        }
    }

    fn answered_in_budget(&self) {
        let mut b = self.breaker.lock().unwrap_or_else(|e| e.into_inner());
        if b.open_since.is_some() {
            eprintln!("oj: store: {} answers again", self.base);
        }
        *b = Breaker::default();
    }

    /// Pushes dropped so far (queue full, or the breaker open).
    #[cfg(test)]
    pub(crate) fn dropped_pushes(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    fn drop_push(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
        if !self.drop_logged.swap(true, Ordering::Relaxed) {
            eprintln!(
                "oj: store: pushes to {} are being dropped (queue full or remote not answering); sharing suffers, nothing else does",
                self.base
            );
        }
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    /// Read-through for a module entry this client's key computation missed
    /// locally. Returns the STORED (ws:/mono:) form; the caller rehomes it.
    pub async fn fetch_module(&self, key: &str) -> Option<CachedModule> {
        // Looked at before waiting for a slot, so a tripped remote costs a
        // caller nothing, and admitted after, since the breaker may have
        // opened meanwhile.
        if self.tripped() {
            return None;
        }
        let _slot = self.in_flight.acquire().await.ok()?;
        let admission = self.admit()?;
        let url = format!("{}/v1/ac/modules/{key}", self.base);
        let started = Instant::now();
        let answered = async {
            let resp = self.authed(self.client.get(&url)).send().await.ok()?;
            if resp.status().is_server_error() {
                return None;
            }
            Some(resp)
        }
        .await;
        let Some(resp) = answered else {
            admission.struck("did not answer");
            return None;
        };
        let body = if resp.status() == reqwest::StatusCode::OK {
            read_capped(resp, MAX_ENTRY_BYTES).await
        } else {
            None
        };
        // The clock covers the body too: a hit that trickles in is as slow
        // as a miss that does.
        if started.elapsed() > self.tuning.slow_fetch {
            admission.struck("answered slowly");
        } else {
            admission.answered_in_budget();
        }
        let module: CachedModule = serde_json::from_slice(&body?).ok()?;
        // The admission gate, applied to what the WIRE delivered: nothing
        // that pins a checkout crosses into this worktree, whatever the
        // server said.
        module.is_relocatable().then_some(module)
    }

    /// Queue a stored-form entry for push. Called from the cache writer
    /// thread; never blocks on the network, and never waits on the queue:
    /// a full queue drops the entry.
    /// Queues `stored` for the substituter under `key`; `label` is the
    /// module's served url, what a finding about the push names.
    pub fn push_module(&self, key: &str, stored: &CachedModule, label: &str) {
        if !self.push {
            return;
        }
        let Ok(body) = serde_json::to_vec(stored) else {
            return;
        };
        if body.len() > MAX_ENTRY_BYTES {
            return;
        }
        let url = format!("{}/v1/ac/modules/{key}", self.base);
        let queued = self.queued_bytes.fetch_add(body.len(), Ordering::Relaxed) + body.len();
        if queued > self.tuning.queue_bytes {
            self.queued_bytes.fetch_sub(body.len(), Ordering::Relaxed);
            self.drop_push();
            return;
        }
        let len = body.len();
        self.pending_pushes.fetch_add(1, Ordering::AcqRel);
        if self
            .push_tx
            .try_send((label.to_string(), url, body))
            .is_err()
        {
            self.pending_pushes.fetch_sub(1, Ordering::AcqRel);
            self.queued_bytes.fetch_sub(len, Ordering::Relaxed);
            self.drop_push();
        }
    }
}

/// The body of `resp`, or None once it is longer than `cap`: the declared
/// length is checked first, then the bytes as they come, so a remote that
/// lies about its length is still read no further than the cap.
async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Option<Vec<u8>> {
    if resp.content_length().is_some_and(|len| len > cap as u64) {
        return None;
    }
    let mut body = Vec::with_capacity(resp.content_length().unwrap_or(0).min(cap as u64) as usize);
    while let Some(chunk) = resp.chunk().await.ok()? {
        if body.len() + chunk.len() > cap {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    //! The consuming edge of the wire, against a live substituter in this
    //! process: what crosses in, what crosses out, and with which token.
    use super::*;
    use std::time::Instant;

    pub(super) fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    async fn substituter(dir: &std::path::Path) -> String {
        let state = crate::store_server::state(dir.to_path_buf(), None, Some("w".into()), u64::MAX);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, crate::store_server::router(state)).await;
        });
        format!("http://{addr}")
    }

    async fn stored(client: &reqwest::Client, base: &str, key: &str) -> Option<CachedModule> {
        let response = client
            .get(format!("{base}/v1/ac/modules/{key}"))
            .send()
            .await
            .unwrap();
        if response.status() != reqwest::StatusCode::OK {
            return None;
        }
        serde_json::from_slice(&response.bytes().await.unwrap()).ok()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pinned_entry_never_crosses_the_wire_in_and_pushes_need_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let base = substituter(dir.path()).await;
        let client = reqwest::Client::new();
        let poison = CachedModule {
            code: "import x from \"/@fs//other/checkout/x.js\";".into(),
            imports: vec!["/@fs//other/checkout/x.js".into()],
            ..Default::default()
        };
        let good = CachedModule {
            code: "export const x = 1;".into(),
            fs_allow: vec!["ws:node_modules/dep".into()],
            ..Default::default()
        };
        // The server refuses the poison; it is planted on disk behind the
        // server's back, as a compromised or older server would hold it, so
        // the client's own gate is what this test exercises.
        let status = client
            .put(format!("{base}/v1/ac/modules/{}", key(1)))
            .bearer_auth("w")
            .body(serde_json::to_vec(&poison).unwrap())
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let planted = dir.path().join("ac/modules").join(&key(1)[..2]);
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(
            planted.join(format!("{}.json", key(1))),
            serde_json::to_vec(&poison).unwrap(),
        )
        .unwrap();
        let status = client
            .put(format!("{base}/v1/ac/modules/{}", key(2)))
            .bearer_auth("w")
            .body(serde_json::to_vec(&good).unwrap())
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, reqwest::StatusCode::CREATED);
        let remote = RemoteStore::connect(&base, Some("w".into()), true).unwrap();
        assert_eq!(
            remote.fetch_module(&key(1)).await,
            None,
            "an entry naming a checkout is refused at the consuming edge"
        );
        assert_eq!(remote.fetch_module(&key(2)).await.as_ref(), Some(&good));
        assert_eq!(remote.fetch_module(&key(9)).await, None, "a miss is a miss");
        assert_eq!(
            remote.fetch_module("../../etc/passwd").await,
            None,
            "a key that is no digest fetches nothing"
        );

        // A push lands, asynchronously, under the write token.
        remote.push_module(&key(3), &good, "/src/m3.ts");
        let deadline = Instant::now() + Duration::from_secs(10);
        while stored(&client, &base, &key(3)).await.as_ref() != Some(&good) {
            assert!(Instant::now() < deadline, "the push never landed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // A second push of the key is a conflict the pusher swallows: the
        // first write stands.
        remote.push_module(&key(3), &poison, "/src/m3.ts");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(stored(&client, &base, &key(3)).await.as_ref(), Some(&good));

        // Without the token nothing is pushed; without `push` nothing is sent.
        let anonymous = RemoteStore::connect(&base, None, true).unwrap();
        anonymous.push_module(&key(4), &good, "/src/m4.ts");
        let reader = RemoteStore::connect(&base, Some("w".into()), false).unwrap();
        reader.push_module(&key(5), &good, "/src/m5.ts");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            stored(&client, &base, &key(4)).await,
            None,
            "pushed without a token"
        );
        assert_eq!(
            stored(&client, &base, &key(5)).await,
            None,
            "pushed with push off"
        );
        assert_eq!(reader.fetch_module(&key(2)).await.as_ref(), Some(&good));
    }
}

#[cfg(test)]
mod breaker_tests {
    //! The budget a remote is held to on the request path: strikes for not
    //! answering and for answering slowly, the cooldown and the probe, the
    //! bound on the push queue, and the cap on a fetched body.
    use super::tests::key;
    use super::*;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use std::sync::atomic::AtomicU64;

    /// A substituter stand-in whose behaviour a test turns: a miss that
    /// takes `delay_ms`, or a hit of `hit_bytes` bytes of code, PUTs that
    /// take `put_delay_ms`, and a count of what it saw.
    #[derive(Default)]
    struct Stub {
        delay_ms: AtomicU64,
        hit_bytes: AtomicUsize,
        puts: AtomicUsize,
        put_delay_ms: AtomicU64,
        gets: AtomicUsize,
        /// GETs being answered right now, and the most there ever were.
        in_flight: AtomicUsize,
        most_in_flight: AtomicUsize,
        /// What a PUT is refused with: None answers 201; Some("") a bare
        /// 409; Some(digest) a 409 naming the bytes the key holds.
        conflict: Mutex<Option<String>>,
    }

    impl Stub {
        fn conflict_with(&self, digest: Option<&str>) {
            *self.conflict.lock().unwrap() = digest.map(str::to_string);
        }
    }

    async fn stand_in() -> (String, Arc<Stub>) {
        let stub = Arc::new(Stub::default());
        async fn on_get(State(s): State<Arc<Stub>>) -> axum::response::Response {
            s.gets.fetch_add(1, Ordering::Relaxed);
            let now = s.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
            s.most_in_flight.fetch_max(now, Ordering::Relaxed);
            let delay = s.delay_ms.load(Ordering::Relaxed);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            s.in_flight.fetch_sub(1, Ordering::Relaxed);
            match s.hit_bytes.load(Ordering::Relaxed) {
                0 => StatusCode::NOT_FOUND.into_response(),
                n => {
                    let module = CachedModule {
                        code: "x".repeat(n),
                        ..Default::default()
                    };
                    serde_json::to_vec(&module).unwrap().into_response()
                }
            }
        }
        async fn on_put(State(s): State<Arc<Stub>>) -> axum::response::Response {
            let delay = s.put_delay_ms.load(Ordering::Relaxed);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            s.puts.fetch_add(1, Ordering::Relaxed);
            match s.conflict.lock().unwrap().clone() {
                None => StatusCode::CREATED.into_response(),
                Some(digest) if digest.is_empty() => StatusCode::CONFLICT.into_response(),
                Some(digest) => (
                    StatusCode::CONFLICT,
                    [(crate::store_server::DIGEST_HEADER, digest)],
                )
                    .into_response(),
            }
        }
        let app = axum::Router::new()
            .route("/v1/ac/modules/{key}", get(on_get).put(on_put))
            .layer(axum::extract::DefaultBodyLimit::max(MAX_ENTRY_BYTES))
            .with_state(Arc::clone(&stub));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), stub)
    }

    // A substituter that is down (here: a port nothing listens on) costs a
    // few fast failures, then nothing: the breaker trips and later misses
    // never touch the network.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_remote_that_is_down_is_given_up_on_after_a_few_failures() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let remote = RemoteStore::connect(&format!("http://{addr}"), None, false).unwrap();
        let key = "ab".repeat(32);
        let started = Instant::now();
        for i in 0..TRIPS_AFTER {
            assert_eq!(remote.fetch_module(&key).await, None);
            assert_eq!(
                remote.tripped(),
                i + 1 == TRIPS_AFTER,
                "after {} failures",
                i + 1
            );
        }
        assert!(
            started.elapsed() < Duration::from_secs(TRIPS_AFTER as u64 * 2),
            "a refused connection fails fast"
        );
        let started = Instant::now();
        for _ in 0..100 {
            assert_eq!(remote.fetch_module(&key).await, None);
        }
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "a tripped remote is not asked"
        );
    }

    // A remote that answers every miss, slowly, is as bad as one that is
    // down: the slow 404s are strikes, the breaker opens, and after the
    // cooldown one probe goes through. A probe that is still slow re-opens
    // it; a probe in budget closes it for good.
    #[tokio::test(flavor = "multi_thread")]
    async fn slow_misses_trip_the_breaker_and_a_probe_follows_the_cooldown() {
        let (base, stub) = stand_in().await;
        let tuning = Tuning {
            cooldown: Duration::from_millis(300),
            slow_fetch: Duration::from_millis(50),
            ..Tuning::default()
        };
        let remote = RemoteStore::connect_with(&base, None, false, tuning).unwrap();
        let key = "ab".repeat(32);
        stub.delay_ms.store(120, Ordering::Relaxed);
        for i in 0..TRIPS_AFTER {
            assert_eq!(remote.fetch_module(&key).await, None);
            assert_eq!(
                remote.tripped(),
                i + 1 == TRIPS_AFTER,
                "after {} slow 404s",
                i + 1
            );
        }
        assert_eq!(stub.gets.load(Ordering::Relaxed), TRIPS_AFTER);
        for _ in 0..20 {
            assert_eq!(remote.fetch_module(&key).await, None);
        }
        assert_eq!(
            stub.gets.load(Ordering::Relaxed),
            TRIPS_AFTER,
            "an open breaker asks nothing"
        );

        // Cooldown over, still slow: exactly one probe, then open again.
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(remote.fetch_module(&key).await, None);
        assert_eq!(
            stub.gets.load(Ordering::Relaxed),
            TRIPS_AFTER + 1,
            "the probe"
        );
        for _ in 0..20 {
            assert_eq!(remote.fetch_module(&key).await, None);
        }
        assert_eq!(
            stub.gets.load(Ordering::Relaxed),
            TRIPS_AFTER + 1,
            "a failed probe re-opens the breaker"
        );

        // Cooldown over, the remote is quick again: the probe closes it.
        stub.delay_ms.store(0, Ordering::Relaxed);
        stub.hit_bytes.store(8, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(
            remote.fetch_module(&key).await.map(|m| m.code),
            Some("xxxxxxxx".into())
        );
        assert!(!remote.tripped());
        for _ in 0..5 {
            assert!(remote.fetch_module(&key).await.is_some());
        }
        assert_eq!(stub.gets.load(Ordering::Relaxed), TRIPS_AFTER + 1 + 6);
    }

    // Pushes never pile up: the queue is bounded by entries and by bytes,
    // what does not fit is dropped (and said once), and while the breaker
    // is open the pusher drops what it dequeues instead of sending it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_push_queue_is_bounded_and_the_pusher_stops_while_tripped() {
        let module = CachedModule {
            code: "export const x = 1;".into(),
            ..Default::default()
        };
        let body_len = serde_json::to_vec(&module).unwrap().len();
        let tuning = Tuning {
            cooldown: Duration::from_secs(600),
            slow_fetch: Duration::from_millis(20),
            queue_entries: 4,
            queue_bytes: body_len * 3,
            ..Tuning::default()
        };

        // The breaker is open (slow misses tripped it): the pusher takes
        // every queued push and drops it, and the stub sees no PUT.
        let (base, stub) = stand_in().await;
        let remote = RemoteStore::connect_with(&base, Some("w".into()), true, tuning).unwrap();
        stub.delay_ms.store(60, Ordering::Relaxed);
        for _ in 0..TRIPS_AFTER {
            assert_eq!(remote.fetch_module(&"ab".repeat(32)).await, None);
        }
        assert!(remote.tripped());
        stub.delay_ms.store(0, Ordering::Relaxed);
        for i in 0..10u8 {
            remote.push_module(&format!("{i:02x}").repeat(32), &module, "/src/m.ts");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            stub.puts.load(Ordering::Relaxed),
            0,
            "nothing is pushed to a remote the breaker holds open"
        );
        assert_eq!(remote.dropped_pushes(), 10, "every push was dropped");
        assert_eq!(
            remote.queued_bytes.load(Ordering::Relaxed),
            0,
            "the queue's byte count is back to nothing"
        );

        // The breaker is closed but the remote takes its time over a PUT:
        // the queue holds three bodies, the rest are dropped at enqueue,
        // and every push is either sent or counted as dropped.
        let (base, stub) = stand_in().await;
        stub.put_delay_ms.store(40, Ordering::Relaxed);
        let remote = RemoteStore::connect_with(&base, Some("w".into()), true, tuning).unwrap();
        for i in 0..32u8 {
            remote.push_module(&format!("{i:02x}").repeat(32), &module, "/src/m.ts");
        }
        let dropped = remote.dropped_pushes();
        assert!(
            dropped >= 32 - 4,
            "32 pushes into a queue of three bodies: {dropped} dropped"
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            stub.puts.load(Ordering::Relaxed) + dropped,
            32,
            "a push is sent or dropped, never lost"
        );
        assert_eq!(remote.queued_bytes.load(Ordering::Relaxed), 0);
    }

    // A remote that answers a hit with more than the wire's largest entry
    // is refused at the cap, not read to the end.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_oversized_body_is_refused() {
        let (base, stub) = stand_in().await;
        let tuning = Tuning {
            slow_fetch: Duration::from_secs(30),
            ..Tuning::default()
        };
        let remote = RemoteStore::connect_with(&base, None, false, tuning).unwrap();
        let key = "ab".repeat(32);
        stub.hit_bytes.store(MAX_ENTRY_BYTES, Ordering::Relaxed);
        assert_eq!(
            remote.fetch_module(&key).await,
            None,
            "a body one JSON wrapper over the cap"
        );
        assert!(
            !remote.tripped(),
            "a refused body is not a strike by itself"
        );
        stub.hit_bytes.store(1024, Ordering::Relaxed);
        assert_eq!(
            remote.fetch_module(&key).await.map(|m| m.code.len()),
            Some(1024)
        );
    }

    // The probe runs inside a request handler, and hyper drops the handler
    // when the browser gives up on the request. A probe dropped mid-await
    // gives the slot back, so the remote is asked again after the cooldown
    // instead of being held shut for the rest of the session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_probe_dropped_mid_flight_gives_the_slot_back() {
        let (base, stub) = stand_in().await;
        let tuning = Tuning {
            cooldown: Duration::from_millis(200),
            slow_fetch: Duration::from_millis(20),
            ..Tuning::default()
        };
        let remote = RemoteStore::connect_with(&base, None, false, tuning).unwrap();
        let key = "ab".repeat(32);
        stub.delay_ms.store(60, Ordering::Relaxed);
        for _ in 0..TRIPS_AFTER {
            assert_eq!(remote.fetch_module(&key).await, None);
        }
        assert!(remote.tripped());
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!remote.tripped(), "the cooldown has passed");

        // The probe goes out and its handler is dropped before the remote
        // answers.
        stub.delay_ms.store(2000, Ordering::Relaxed);
        let probe = remote.fetch_module(&key);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), probe)
                .await
                .is_err(),
            "the probe was still waiting on the remote"
        );
        assert_eq!(
            stub.gets.load(Ordering::Relaxed),
            TRIPS_AFTER + 1,
            "the probe was sent"
        );
        assert!(
            !remote.tripped(),
            "a dropped probe does not hold the breaker shut"
        );

        // The remote is quick again: the next fetch is the probe, and it
        // closes the breaker.
        stub.delay_ms.store(0, Ordering::Relaxed);
        stub.hit_bytes.store(4, Ordering::Relaxed);
        assert_eq!(
            remote.fetch_module(&key).await.map(|m| m.code),
            Some("xxxx".into())
        );
        assert_eq!(stub.gets.load(Ordering::Relaxed), TRIPS_AFTER + 2);
        assert!(!remote.tripped());
    }

    // A probe that is neither concluded nor dropped (its future parked
    // somewhere for good) expires after the fetch timeout, and the slot is
    // free again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_probe_without_a_verdict_expires() {
        let (base, stub) = stand_in().await;
        let tuning = Tuning {
            cooldown: Duration::from_millis(100),
            slow_fetch: Duration::from_millis(20),
            probe_expiry: Duration::from_millis(150),
            ..Tuning::default()
        };
        let remote = RemoteStore::connect_with(&base, None, false, tuning).unwrap();
        let key = "ab".repeat(32);
        stub.delay_ms.store(60, Ordering::Relaxed);
        for _ in 0..TRIPS_AFTER {
            assert_eq!(remote.fetch_module(&key).await, None);
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        let held = remote.admit().expect("the cooldown has passed");
        assert!(held.probe.is_some(), "this admission is the probe");
        assert!(
            remote.tripped(),
            "while the probe is out, everyone else waits"
        );
        assert!(remote.admit().is_none());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!remote.tripped(), "an expired probe holds nothing");
        stub.delay_ms.store(0, Ordering::Relaxed);
        stub.hit_bytes.store(4, Ordering::Relaxed);
        assert!(remote.fetch_module(&key).await.is_some());
        assert!(!remote.tripped());
        std::mem::forget(held);
    }

    // An eager crawl asks for many modules at once; the wire sees at most
    // MAX_IN_FLIGHT of them at a time, and every one is still answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn fetches_in_flight_are_bounded() {
        let (base, stub) = stand_in().await;
        let tuning = Tuning {
            slow_fetch: Duration::from_secs(30),
            ..Tuning::default()
        };
        let remote = RemoteStore::connect_with(&base, None, false, tuning).unwrap();
        stub.delay_ms.store(50, Ordering::Relaxed);
        stub.hit_bytes.store(4, Ordering::Relaxed);
        // Spawned all at once (collected, not awaited one by one).
        let fetches: Vec<_> = (0..50u8)
            .map(|i| {
                let remote = Arc::clone(&remote);
                tokio::spawn(
                    async move { remote.fetch_module(&format!("{i:02x}").repeat(32)).await },
                )
            })
            .collect();
        for fetch in fetches {
            assert!(fetch.await.unwrap().is_some());
        }
        assert_eq!(stub.gets.load(Ordering::Relaxed), 50);
        let most = stub.most_in_flight.load(Ordering::Relaxed);
        assert!(most <= MAX_IN_FLIGHT, "{most} fetches in flight at once");
        assert!(most > 1, "the fetches did run concurrently: {most}");
    }

    fn digest_of(module: &CachedModule) -> String {
        blake3::hash(&serde_json::to_vec(module).unwrap())
            .to_hex()
            .to_string()
    }

    // A 409 naming the same bytes is a race this pusher lost, and nothing
    // is recorded. One naming other bytes is a compile of the same inputs
    // that did not reproduce: counted on every refusal, recorded once per
    // module, with both digests.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_refused_with_the_same_bytes_is_nothing_and_other_bytes_are_a_finding() {
        let (base, stub) = stand_in().await;
        let remote = RemoteStore::connect(&base, Some("w".into()), true).unwrap();
        let module = CachedModule {
            code: "export const a = 1;".into(),
            ..Default::default()
        };
        let ours = digest_of(&module);

        stub.conflict_with(Some(&ours));
        remote.push_module(&key(1), &module, "/src/a.ts");
        assert!(remote.flush(Duration::from_secs(10)).await);
        assert_eq!(stub.puts.load(Ordering::Relaxed), 1);
        assert_eq!(remote.diverged_count(), 0, "the same bytes lost a race");
        assert!(remote.divergences().is_empty());

        let theirs = "f".repeat(64);
        stub.conflict_with(Some(&theirs));
        remote.push_module(&key(1), &module, "/src/a.ts");
        remote.push_module(&key(1), &module, "/src/a.ts");
        remote.push_module(&key(2), &module, "/src/b.ts");
        assert!(remote.flush(Duration::from_secs(10)).await);
        assert_eq!(remote.diverged_count(), 3, "every refusal counts");
        assert_eq!(
            remote.divergences(),
            vec![
                Divergence {
                    label: "/src/a.ts".into(),
                    ours: ours.clone(),
                    theirs: theirs.clone(),
                },
                Divergence {
                    label: "/src/b.ts".into(),
                    ours,
                    theirs,
                },
            ],
            "one record per module, in the order found"
        );
    }

    // A substituter that answers 409 without saying what it holds (an
    // older one) is read as a lost race: no finding without the evidence.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conflict_without_a_digest_is_read_as_a_lost_race() {
        let (base, stub) = stand_in().await;
        let remote = RemoteStore::connect(&base, Some("w".into()), true).unwrap();
        let module = CachedModule {
            code: "export const a = 1;".into(),
            ..Default::default()
        };
        stub.conflict_with(Some(""));
        remote.push_module(&key(1), &module, "/src/a.ts");
        assert!(remote.flush(Duration::from_secs(10)).await);
        assert_eq!(stub.puts.load(Ordering::Relaxed), 1);
        assert_eq!(remote.diverged_count(), 0);
        assert!(remote.divergences().is_empty());
    }

    // Records are bounded (a fleet-wide impurity would otherwise fill
    // memory with one record per module); the count is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn divergence_records_are_capped_and_the_count_is_not() {
        let (base, stub) = stand_in().await;
        let remote = RemoteStore::connect(&base, Some("w".into()), true).unwrap();
        let module = CachedModule {
            code: "export const a = 1;".into(),
            ..Default::default()
        };
        stub.conflict_with(Some(&"e".repeat(64)));
        let extra = 5;
        for i in 0..DIVERGENCES_KEPT + extra {
            remote.push_module(&key(1), &module, &format!("/src/m{i}.ts"));
        }
        assert!(remote.flush(Duration::from_secs(20)).await);
        assert_eq!(remote.diverged_count(), DIVERGENCES_KEPT + extra);
        let kept = remote.divergences();
        assert_eq!(kept.len(), DIVERGENCES_KEPT);
        assert_eq!(kept[0].label, "/src/m0.ts");
        assert_eq!(
            kept[DIVERGENCES_KEPT - 1].label,
            format!("/src/m{}.ts", DIVERGENCES_KEPT - 1)
        );
    }

    // A flush waits for the pushes in flight, within its bound: the slow
    // ones are still counted when it gives up and drained when it returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_flush_waits_out_the_queue_and_gives_up_on_time() {
        let (base, stub) = stand_in().await;
        let remote = RemoteStore::connect(&base, Some("w".into()), true).unwrap();
        assert!(
            remote.flush(Duration::ZERO).await,
            "nothing queued: nothing to wait for"
        );
        stub.put_delay_ms.store(400, Ordering::Relaxed);
        let module = CachedModule {
            code: "export const a = 1;".into(),
            ..Default::default()
        };
        remote.push_module(&key(1), &module, "/src/a.ts");
        remote.push_module(&key(2), &module, "/src/b.ts");
        assert!(
            !remote.flush(Duration::from_millis(50)).await,
            "two pushes of 400 ms each are not done in 50 ms"
        );
        assert!(remote.flush(Duration::from_secs(10)).await);
        assert_eq!(stub.puts.load(Ordering::Relaxed), 2);
        assert!(
            remote.flush(Duration::ZERO).await,
            "drained once, drained still"
        );
    }

    // A push that never leaves (push off, a body over the limit) holds no
    // flush. (One without a token leaves and is refused by the server: that
    // is the pinned-entry test's case.)
    #[tokio::test(flavor = "multi_thread")]
    async fn pushes_that_never_leave_hold_no_flush() {
        let (base, stub) = stand_in().await;
        let module = CachedModule {
            code: "export const a = 1;".into(),
            ..Default::default()
        };
        let reader = RemoteStore::connect(&base, Some("w".into()), false).unwrap();
        reader.push_module(&key(1), &module, "/src/a.ts");
        assert!(reader.flush(Duration::ZERO).await);
        let huge = CachedModule {
            code: "x".repeat(MAX_ENTRY_BYTES),
            ..Default::default()
        };
        let remote = RemoteStore::connect(&base, Some("w".into()), true).unwrap();
        remote.push_module(&key(1), &huge, "/src/huge.ts");
        assert!(remote.flush(Duration::ZERO).await);
        assert_eq!(stub.puts.load(Ordering::Relaxed), 0, "nothing was sent");
    }
}
