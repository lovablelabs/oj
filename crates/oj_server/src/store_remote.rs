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
//! [`COOLDOWN`] to see whether the remote is back. Pushes queue behind a
//! bound and are dropped, not waited for, when the queue is full or the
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
    pub queue_entries: usize,
    pub queue_bytes: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            cooldown: COOLDOWN,
            slow_fetch: SLOW_FETCH,
            queue_entries: PUSH_QUEUE_ENTRIES,
            queue_bytes: PUSH_QUEUE_BYTES,
        }
    }
}

/// The breaker: closed while the remote answers in budget, open after
/// [`TRIPS_AFTER`] strikes in a row, half-open (one probe in flight) once
/// the cooldown has passed. The probe's outcome closes or re-opens it.
#[derive(Default)]
struct Breaker {
    strikes: usize,
    open_since: Option<Instant>,
    probing: bool,
}

pub struct RemoteStore {
    base: String,
    token: Option<String>,
    push: bool,
    client: reqwest::Client,
    tuning: Tuning,
    breaker: Mutex<Breaker>,
    /// Fire-and-forget pushes run on their own small thread to keep the
    /// cache writer thread off the network. The channel is bounded by
    /// entries; `queued_bytes` bounds it by size.
    push_tx: std::sync::mpsc::SyncSender<(String, Vec<u8>)>,
    queued_bytes: AtomicUsize,
    /// Pushes that never left: queue full, or the breaker open. Logged once.
    dropped: AtomicUsize,
    drop_logged: AtomicBool,
}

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
            std::sync::mpsc::sync_channel::<(String, Vec<u8>)>(tuning.queue_entries);
        let store = Arc::new(RemoteStore {
            base,
            token,
            push,
            client,
            tuning,
            breaker: Mutex::new(Breaker::default()),
            push_tx,
            queued_bytes: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            drop_logged: AtomicBool::new(false),
        });
        if store.push {
            let pusher = Arc::clone(&store);
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("push runtime");
                while let Ok((url, body)) = push_rx.recv() {
                    pusher.queued_bytes.fetch_sub(body.len(), Ordering::Relaxed);
                    // A remote that is not answering reads is not sent
                    // writes either: the queue drains instead of piling up
                    // behind a timeout per entry. (A look, not `tripped()`:
                    // the probe slot belongs to a fetch, which reports back.)
                    if pusher.held_open() {
                        pusher.drop_push();
                        continue;
                    }
                    let req = pusher
                        .authed(pusher.client.put(&url))
                        .timeout(PUSH_TIMEOUT)
                        .body(body);
                    // Best-effort: 409 means someone else already published
                    // this key, which is success; errors only cost sharing.
                    let _ = rt.block_on(async { req.send().await });
                }
            });
        }
        Some(store)
    }

    /// Whether the remote is left alone right now. An open breaker whose
    /// cooldown has passed answers `false` exactly once: that caller is the
    /// probe, and its result decides for everyone else.
    pub(crate) fn tripped(&self) -> bool {
        let mut b = self.breaker.lock().unwrap_or_else(|e| e.into_inner());
        match b.open_since {
            None => false,
            Some(_) if b.probing => true,
            Some(since) if since.elapsed() >= self.tuning.cooldown => {
                b.probing = true;
                false
            }
            Some(_) => true,
        }
    }

    /// Whether the breaker is open, without touching the probe.
    fn held_open(&self) -> bool {
        self.breaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .open_since
            .is_some()
    }

    fn struck(&self, why: &str) {
        let mut b = self.breaker.lock().unwrap_or_else(|e| e.into_inner());
        if b.probing {
            // The probe failed: another cooldown, quietly.
            b.probing = false;
            b.open_since = Some(Instant::now());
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
        if self.tripped() {
            return None;
        }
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
            self.struck("did not answer");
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
            self.struck("answered slowly");
        } else {
            self.answered_in_budget();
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
    pub fn push_module(&self, key: &str, stored: &CachedModule) {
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
        if self.push_tx.try_send((url, body)).is_err() {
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

    fn key(n: u8) -> String {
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
        remote.push_module(&key(3), &good);
        let deadline = Instant::now() + Duration::from_secs(10);
        while stored(&client, &base, &key(3)).await.as_ref() != Some(&good) {
            assert!(Instant::now() < deadline, "the push never landed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // A second push of the key is a conflict the pusher swallows: the
        // first write stands.
        remote.push_module(&key(3), &poison);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(stored(&client, &base, &key(3)).await.as_ref(), Some(&good));

        // Without the token nothing is pushed; without `push` nothing is sent.
        let anonymous = RemoteStore::connect(&base, None, true).unwrap();
        anonymous.push_module(&key(4), &good);
        let reader = RemoteStore::connect(&base, Some("w".into()), false).unwrap();
        reader.push_module(&key(5), &good);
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
    }

    async fn stand_in() -> (String, Arc<Stub>) {
        let stub = Arc::new(Stub::default());
        async fn on_get(State(s): State<Arc<Stub>>) -> axum::response::Response {
            s.gets.fetch_add(1, Ordering::Relaxed);
            let delay = s.delay_ms.load(Ordering::Relaxed);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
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
        async fn on_put(State(s): State<Arc<Stub>>) -> StatusCode {
            let delay = s.put_delay_ms.load(Ordering::Relaxed);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            s.puts.fetch_add(1, Ordering::Relaxed);
            StatusCode::CREATED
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
            remote.push_module(&format!("{i:02x}").repeat(32), &module);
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
            remote.push_module(&format!("{i:02x}").repeat(32), &module);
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
}
