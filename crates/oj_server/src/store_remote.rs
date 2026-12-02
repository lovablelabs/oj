// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The client side of the oj store's wire (pulp P3): Metro's chain. The local
//! shared store is consulted first (PersistentCache); on a miss, the remote
//! substituter is read through and the entry is written back locally, so the
//! fleet's second sandbox pays one HTTP GET instead of a compile. Pushing is
//! separate and explicit: the dev server pushes only when `OJ_STORE_PUSH=1`
//! AND a token is set — untrusted contexts hold read-only tokens and the
//! server's write-once entries bound what even a leaked write token can do.
//!
//! Trust at the consuming edge: a fetched entry is admitted only if its
//! stored form passes `CachedModule::is_relocatable` (a remote can never pin
//! this worktree into serving another checkout's paths) and only under the
//! key the CLIENT computed (a remote cannot choose which module its bytes
//! stand in for). Entry signing is designed (Nix narinfo model) but not yet
//! wired; until then the write token is the trust boundary.

use std::sync::Arc;
use std::time::Duration;

use oj_cache::CachedModule;

/// A substituter is on the request path: a connect that takes longer than
/// this, or a whole fetch longer than [`READ_TIMEOUT`], counts as a failure.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Consecutive failures after which the remote is not asked again.
const TRIPS_AFTER: usize = 3;

pub struct RemoteStore {
    base: String,
    token: Option<String>,
    push: bool,
    client: reqwest::Client,
    /// Read-throughs that failed in a row (a connect error, a timeout, a 5xx).
    /// Past [`TRIPS_AFTER`] the remote is left alone for the rest of the
    /// session: a substituter that is down must not turn every cold compile
    /// into a wait. A success starts the count over.
    failures: std::sync::atomic::AtomicUsize,
    /// Fire-and-forget pushes run on their own small thread to keep the
    /// cache writer thread off the network.
    push_tx: std::sync::mpsc::Sender<(String, Vec<u8>)>,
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
        let base = base.trim_end_matches('/').to_string();
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(READ_TIMEOUT)
            .build()
            .ok()?;
        let (push_tx, push_rx) = std::sync::mpsc::channel::<(String, Vec<u8>)>();
        let store = Arc::new(RemoteStore {
            base,
            token,
            push,
            client,
            failures: std::sync::atomic::AtomicUsize::new(0),
            push_tx,
        });
        if store.push {
            let pusher = Arc::clone(&store);
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("push runtime");
                while let Ok((url, body)) = push_rx.recv() {
                    let req = pusher.authed(pusher.client.put(&url)).body(body);
                    // Best-effort: 409 means someone else already published
                    // this key, which is success; errors only cost sharing.
                    let _ = rt.block_on(async { req.send().await });
                }
            });
        }
        Some(store)
    }

    /// Whether the remote is left alone for the rest of the session.
    pub(crate) fn tripped(&self) -> bool {
        self.failures.load(std::sync::atomic::Ordering::Relaxed) >= TRIPS_AFTER
    }

    fn failed(&self) {
        let before = self
            .failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if before + 1 == TRIPS_AFTER {
            eprintln!(
                "oj: store: {} did not answer {TRIPS_AFTER} times; not asked again this session",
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
        let answered = async {
            let resp = self.authed(self.client.get(&url)).send().await.ok()?;
            let status = resp.status();
            if status.is_server_error() {
                return None;
            }
            Some((status, resp))
        }
        .await;
        let Some((status, resp)) = answered else {
            self.failed();
            return None;
        };
        self.failures.store(0, std::sync::atomic::Ordering::Relaxed);
        if status != reqwest::StatusCode::OK {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        let module: CachedModule = serde_json::from_slice(&bytes).ok()?;
        // The admission gate, applied to what the WIRE delivered: nothing
        // that pins a checkout crosses into this worktree, whatever the
        // server said.
        module.is_relocatable().then_some(module)
    }

    /// Queue a stored-form entry for push. Called from the cache writer
    /// thread; never blocks on the network.
    pub fn push_module(&self, key: &str, stored: &CachedModule) {
        if !self.push {
            return;
        }
        if let Ok(body) = serde_json::to_vec(stored) {
            let url = format!("{}/v1/ac/modules/{key}", self.base);
            let _ = self.push_tx.send((url, body));
        }
    }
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
        let state = crate::store_server::state(dir.to_path_buf(), None, Some("w".into()));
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
        for (k, module) in [(key(1), &poison), (key(2), &good)] {
            let status = client
                .put(format!("{base}/v1/ac/modules/{k}"))
                .bearer_auth("w")
                .body(serde_json::to_vec(module).unwrap())
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, reqwest::StatusCode::CREATED);
        }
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
    use super::*;
    use std::time::Instant;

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
}
