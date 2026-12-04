// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The oj store's wire (pulp P3): a deliberately boring HTTP substituter,
//! shaped like Metro's store and Nix's substituters had a child.
//!
//! ```text
//! GET    /v1/ac/{ns}/{key}   action-cache entry (modules: the CachedModule JSON)
//! PUT    /v1/ac/{ns}/{key}   write-once: 201, or 409 if present (with the
//!                            held entry's blake3 in `oj-store-digest`)
//! DELETE /v1/ac/{ns}/{key}   operator purge (write token): 204, or 404
//! GET    /v1/cas/{blake3}    content-addressed blob
//! HEAD   /v1/cas/{blake3}
//! PUT    /v1/cas/{blake3}    write-once; body must match its digest
//! DELETE /v1/cas/{blake3}    operator purge (write token): 204, or 404
//! POST   /v1/cas/missing     {"digests":[..]} -> {"missing":[..]}  (at most 4096)
//! ```
//!
//! Write-once entries and split read/write tokens are the CREEP lesson
//! (CVE-2025-36852): in a shared first-write-wins cache with one credential,
//! anyone who can open a PR can poison what main will later hit. Here a PUT
//! can never replace, untrusted consumers hold read-only tokens, and a bad
//! entry costs one key. Write-once also means the first writer wins for
//! good, so an operator holding the write token can DELETE a key (the one
//! way an entry ever leaves) and let the next honest push take it.
//!
//! What a write token can do is bounded three ways: an AC body must be a
//! `CachedModule` that passes `is_relocatable` (an entry no client would
//! ever admit is never stored), a CAS body must hash to its name, and the
//! store as a whole has a byte quota (`max_bytes`): a PUT that would take it
//! over answers 507 and writes nothing.
//!
//! Auth: `OJ_STORE_READ_TOKEN` (unset = public reads) and
//! `OJ_STORE_WRITE_TOKEN` (unset = writes refused), both bearer tokens,
//! compared in constant time. Entries are not signed: the write token is
//! the trust boundary (see `store_remote`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::stream;
use tokio::io::AsyncReadExt;

pub const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_AC_BYTES: usize = 16 * 1024 * 1024;
/// The byte quota `oj store serve` applies when none is given.
pub const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// A file is served in reads of this size, never loaded whole.
const STREAM_CHUNK: usize = 256 * 1024;
/// The most digests one `POST /v1/cas/missing` looks up: each is a stat,
/// and reads may be public, so the list is bounded like a body is.
pub const MAX_MISSING_DIGESTS: usize = 4096;
/// The header a 409 carries: blake3 of the entry the key already holds. A
/// pusher compares it with its own body's digest: the same bytes lost a
/// race, which is nothing; other bytes under the same key mean a compile
/// of the same inputs did not reproduce, which it reports.
pub const DIGEST_HEADER: &str = "oj-store-digest";
/// A `.tmp-` file under `ac/` or `cas/` older than this at boot is a PUT
/// that crashed mid-write: swept before the quota counts the directory. A
/// younger one may be a PUT of another server over the same directory and
/// is left alone (and counted, since it holds disk).
const TMP_SWEEP_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

pub struct StoreServer {
    dir: PathBuf,
    read_token: Option<String>,
    write_token: Option<String>,
    /// The most bytes `ac/` and `cas/` together may hold.
    max_bytes: u64,
    /// What they hold now: counted on boot, kept by every PUT and DELETE.
    used: AtomicU64,
    /// Entry PUTs refused because the key held OTHER bytes: each is a
    /// second compile of the same inputs that did not reproduce the first.
    diverged: AtomicU64,
}

/// A server over `dir` with its tokens (`None` read token: public reads;
/// `None` write token: writes refused) and its byte quota. Sweeps the stale
/// temp files of crashed PUTs, then counts what `dir` already holds, so a
/// quota holds across restarts and a crash costs no quota for good.
pub(crate) fn state(
    dir: PathBuf,
    read_token: Option<String>,
    write_token: Option<String>,
    max_bytes: u64,
) -> Arc<StoreServer> {
    sweep_stale_temps(&dir.join("ac"));
    sweep_stale_temps(&dir.join("cas"));
    let used = bytes_under(&dir.join("ac")) + bytes_under(&dir.join("cas"));
    Arc::new(StoreServer {
        dir,
        read_token,
        write_token,
        max_bytes,
        used: AtomicU64::new(used),
        diverged: AtomicU64::new(0),
    })
}

impl StoreServer {
    /// Bytes the store holds, as the quota sees them.
    pub(crate) fn used_bytes(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// Entry PUTs refused because the key held other bytes.
    #[cfg(test)]
    pub(crate) fn diverged_writes(&self) -> u64 {
        self.diverged.load(Ordering::Relaxed)
    }

    /// Takes `len` bytes of quota, or none when they would not fit.
    fn reserve(&self, len: u64) -> Result<(), StatusCode> {
        let mut used = self.used.load(Ordering::Relaxed);
        loop {
            if used.saturating_add(len) > self.max_bytes {
                return Err(StatusCode::INSUFFICIENT_STORAGE);
            }
            match self.used.compare_exchange_weak(
                used,
                used + len,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(now) => used = now,
            }
        }
    }

    fn release(&self, len: u64) {
        self.used.fetch_sub(len, Ordering::Relaxed);
    }
}

/// Whether `name` is a write-once aside file (`<key>.tmp-<tag>`).
fn is_temp_name(name: &str) -> bool {
    name.contains(".tmp-")
}

/// Removes every aside file under `dir` older than [`TMP_SWEEP_MIN_AGE`].
fn sweep_stale_temps(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            sweep_stale_temps(&path);
            continue;
        }
        if !is_temp_name(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_none_or(|age| age >= TMP_SWEEP_MIN_AGE);
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The size of every regular file under `dir` (0 for a dir that is not there).
fn bytes_under(dir: &Path) -> u64 {
    let mut total = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            total += bytes_under(&path);
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

/// The endpoints over `state`.
pub(crate) fn router(state: Arc<StoreServer>) -> Router {
    Router::new()
        .route(
            "/v1/ac/{ns}/{key}",
            get(ac_get).put(ac_put).delete(ac_delete),
        )
        .route(
            "/v1/cas/{hash}",
            get(cas_get).head(cas_head).put(cas_put).delete(cas_delete),
        )
        .route("/v1/cas/missing", post(cas_missing))
        // axum's default body limit is 2 MiB, under both of ours.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BLOB_BYTES))
        .with_state(state)
}

pub async fn serve(dir: PathBuf, host: &str, port: u16, max_bytes: u64) -> Result<(), String> {
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let state = state(
        dir,
        oj_env::get().knobs.store_read_token.clone(),
        oj_env::get().knobs.store_write_token.clone(),
        max_bytes,
    );
    let app = router(Arc::clone(&state));
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    eprintln!(
        "oj store: serving {} on http://{addr} (reads {}, writes {}, {} of {} MiB used)",
        state.dir.display(),
        if state.read_token.is_some() {
            "token"
        } else {
            "public"
        },
        if state.write_token.is_some() {
            "token"
        } else {
            "DISABLED"
        },
        state.used_bytes() >> 20,
        state.max_bytes >> 20,
    );
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// Token equality that takes the same time whatever the first differing
/// byte is, so a caller cannot grow a guess one byte at a time. Only the
/// length is answered early, and the length of a token is no secret.
pub(crate) fn same_token(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn presents(headers: &HeaderMap, token: Option<&str>) -> bool {
    matches!((bearer(headers), token), (Some(b), Some(t)) if same_token(b, t))
}

fn can_read(s: &StoreServer, headers: &HeaderMap) -> bool {
    // The write token also reads: a pusher must be able to probe.
    s.read_token.is_none()
        || presents(headers, s.read_token.as_deref())
        || presents(headers, s.write_token.as_deref())
}

fn can_write(s: &StoreServer, headers: &HeaderMap) -> bool {
    presents(headers, s.write_token.as_deref())
}

fn valid_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_ns(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn ac_path(s: &StoreServer, ns: &str, key: &str) -> Option<PathBuf> {
    (valid_ns(ns) && valid_hex(key, 64)).then(|| {
        s.dir
            .join("ac")
            .join(ns)
            .join(&key[..2])
            .join(format!("{key}.json"))
    })
}

fn cas_path(s: &StoreServer, hash: &str) -> Option<PathBuf> {
    valid_hex(hash, 64).then(|| s.dir.join("cas").join(&hash[..2]).join(hash))
}

/// Whether an AC body is an entry some client could admit: a `CachedModule`
/// nothing in which pins a checkout. `modules` is the only namespace with a
/// shape today; the others take the same gate until they have their own.
fn admissible_entry(body: &[u8]) -> bool {
    body.len() <= MAX_AC_BYTES
        && serde_json::from_slice::<oj_cache::CachedModule>(body)
            .is_ok_and(|module| module.is_relocatable())
}

/// Write-once publish: the bytes go to a temp file of this request's own and
/// are hard-linked into place, so a reader never sees a partial entry and
/// two writers of one key cannot mix: the link either creates the name or
/// finds it taken (409), whatever the other writer is doing meanwhile. The
/// temp name carries a random part (`integrity::temp_tag`), so nothing else
/// with write access to the directory can plant a link at it beforehand.
fn write_once(path: &Path, bytes: &[u8]) -> Result<(), StatusCode> {
    let tmp = path.with_extension(format!("tmp-{}", oj_cache::integrity::temp_tag()));
    write_once_via(path, &tmp, bytes)
}

/// [`write_once`] with the temp path chosen: the temp file is created new,
/// never opened through whatever is at that path already.
fn write_once_via(path: &Path, tmp: &Path, bytes: &[u8]) -> Result<(), StatusCode> {
    if path.exists() {
        return Err(StatusCode::CONFLICT);
    }
    let parent = path.parent().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    std::fs::create_dir_all(parent).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    oj_cache::integrity::write_new(tmp, bytes).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let linked = std::fs::hard_link(tmp, path);
    let _ = std::fs::remove_file(tmp);
    match linked {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(StatusCode::CONFLICT),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// `write_once` under the quota and off the runtime: a key the store
/// already holds is a conflict whatever the quota says (its bytes are
/// counted already); otherwise the bytes are reserved first, written on the
/// blocking pool, and given back when nothing landed.
async fn store(s: &StoreServer, path: PathBuf, body: Bytes) -> Result<(), StatusCode> {
    if tokio::fs::metadata(&path).await.is_ok() {
        return Err(StatusCode::CONFLICT);
    }
    let len = body.len() as u64;
    s.reserve(len)?;
    let written = tokio::task::spawn_blocking(move || write_once(&path, &body))
        .await
        .unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR));
    if written.is_err() {
        s.release(len);
    }
    written
}

/// Removes `path` and gives its bytes back to the quota: 204, or 404.
async fn purge(s: &StoreServer, path: PathBuf) -> StatusCode {
    let removed = tokio::task::spawn_blocking(move || {
        let len = std::fs::metadata(&path).ok()?.len();
        std::fs::remove_file(&path).ok()?;
        Some(len)
    })
    .await
    .ok()
    .flatten();
    match removed {
        Some(len) => {
            s.release(len);
            StatusCode::NO_CONTENT
        }
        None => StatusCode::NOT_FOUND,
    }
}

/// The file at `path` as a streamed body, or 404. Only the open is awaited
/// here; the reads run as the client takes the bytes.
async fn file_body(path: &Path, content_type: &'static str, immutable: bool) -> Response {
    let Ok(file) = tokio::fs::File::open(path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let len = file.metadata().await.ok().map(|m| m.len());
    let chunks = stream::unfold(file, |mut file| async move {
        let mut buf = vec![0u8; STREAM_CHUNK];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(Bytes::from(buf)), file))
            }
            Err(e) => Some((Err(e), file)),
        }
    });
    let mut response = Body::from_stream(chunks).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    if let Some(len) = len {
        headers.insert(header::CONTENT_LENGTH, len.into());
    }
    if immutable {
        headers.insert(
            header::CACHE_CONTROL,
            "public, max-age=31536000, immutable".parse().unwrap(),
        );
    }
    response
}

async fn ac_get(
    State(s): State<Arc<StoreServer>>,
    AxPath((ns, key)): AxPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !can_read(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = ac_path(&s, &ns, &key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    file_body(&path, "application/json", false).await
}

async fn ac_put(
    State(s): State<Arc<StoreServer>>,
    AxPath((ns, key)): AxPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !can_write(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = ac_path(&s, &ns, &key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !admissible_entry(&body) {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    match store(&s, path.clone(), body.clone()).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(StatusCode::CONFLICT) => conflict(&s, &path, &body, &ns, &key).await,
        Err(code) => code.into_response(),
    }
}

/// The 409 of an entry PUT: with the digest of what the key holds, so the
/// pusher can tell a lost race from other bytes. Other bytes are counted
/// and logged here too: the operator of a substituter sees which keys the
/// fleet does not reproduce. A key purged between the refusal and this
/// read answers a bare 409.
async fn conflict(s: &StoreServer, path: &Path, body: &[u8], ns: &str, key: &str) -> Response {
    let Ok(held) = tokio::fs::read(path).await else {
        return StatusCode::CONFLICT.into_response();
    };
    let theirs = blake3::hash(body).to_hex().to_string();
    let ours = blake3::hash(&held).to_hex().to_string();
    if theirs != ours {
        s.diverged.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "oj store: {ns}/{key}: a second writer sent other bytes (held {}, sent {}); the first write stands",
            &ours[..12],
            &theirs[..12]
        );
    }
    (StatusCode::CONFLICT, [(DIGEST_HEADER, ours)]).into_response()
}

async fn ac_delete(
    State(s): State<Arc<StoreServer>>,
    AxPath((ns, key)): AxPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !can_write(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = ac_path(&s, &ns, &key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    purge(&s, path).await.into_response()
}

async fn cas_get(
    State(s): State<Arc<StoreServer>>,
    AxPath(hash): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    if !can_read(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = cas_path(&s, &hash) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    file_body(&path, "application/octet-stream", true).await
}

async fn cas_head(
    State(s): State<Arc<StoreServer>>,
    AxPath(hash): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    if !can_read(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = cas_path(&s, &hash) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match tokio::fs::metadata(&path).await {
        Ok(meta) if meta.is_file() => StatusCode::OK.into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn cas_put(
    State(s): State<Arc<StoreServer>>,
    AxPath(hash): AxPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !can_write(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = cas_path(&s, &hash) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if body.len() > MAX_BLOB_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    // CAS self-verification: the name IS the digest, so a tampered or
    // corrupted upload cannot land under an honest name. Hashing 64 MiB is
    // real work, so it runs off the runtime too.
    let digest = {
        let body = body.clone();
        tokio::task::spawn_blocking(move || blake3::hash(&body).to_hex().to_string())
            .await
            .unwrap_or_default()
    };
    if digest != hash {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    match store(&s, path, body).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        // A CAS conflict is success by definition: identical content.
        Err(StatusCode::CONFLICT) => StatusCode::OK.into_response(),
        Err(code) => code.into_response(),
    }
}

async fn cas_delete(
    State(s): State<Arc<StoreServer>>,
    AxPath(hash): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    if !can_write(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = cas_path(&s, &hash) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    purge(&s, path).await.into_response()
}

#[derive(serde::Deserialize)]
struct MissingReq {
    digests: Vec<String>,
}

async fn cas_missing(
    State(s): State<Arc<StoreServer>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !can_read(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(req) = serde_json::from_slice::<MissingReq>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if req.digests.len() > MAX_MISSING_DIGESTS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut missing: Vec<&String> = Vec::new();
    for digest in &req.digests {
        let present = match cas_path(&s, digest) {
            Some(path) => tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file()),
            None => false,
        };
        if !present {
            missing.push(digest);
        }
    }
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "missing": missing }).to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    //! The wire's contract under what an untrusted client can send: names
    //! that are no digest or namespace, bodies that are no module, writes
    //! without the token, and a second write of a key.
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    pub(super) fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    pub(super) fn entry(code: &str) -> Vec<u8> {
        serde_json::to_vec(&oj_cache::CachedModule {
            code: code.into(),
            ..Default::default()
        })
        .unwrap()
    }

    pub(super) async fn call(
        app: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                out.extend(files_under(&e.path()));
            } else {
                out.push(e.path());
            }
        }
        out
    }

    #[tokio::test]
    async fn names_that_are_no_digest_or_namespace_are_refused_and_write_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(
            dir.path().to_path_buf(),
            None,
            Some("w".into()),
            u64::MAX,
        ));
        let module = entry("");
        for uri in [
            format!("/v1/ac/modules/{}", &key(1)[..63]),
            format!("/v1/ac/modules/{}X", &key(1)[..63]),
            format!("/v1/ac/modules/{}", key(0xab).to_uppercase()),
            format!("/v1/ac/..%2F..%2Fetc/{}", key(1)),
            format!("/v1/ac/mod.ules/{}", key(1)),
            format!("/v1/ac/{}/{}", "n".repeat(65), key(1)),
            "/v1/cas/nothex".to_string(),
            format!("/v1/cas/{}", &key(2)[..60]),
        ] {
            let (put, _) = call(&app, Method::PUT, &uri, Some("w"), module.clone()).await;
            assert_eq!(put, StatusCode::BAD_REQUEST, "PUT {uri}");
            let (get, _) = call(&app, Method::GET, &uri, None, Vec::new()).await;
            assert_eq!(get, StatusCode::BAD_REQUEST, "GET {uri}");
            let (del, _) = call(&app, Method::DELETE, &uri, Some("w"), Vec::new()).await;
            assert_eq!(del, StatusCode::BAD_REQUEST, "DELETE {uri}");
        }
        assert!(
            files_under(dir.path()).is_empty(),
            "{:?}",
            files_under(dir.path())
        );
    }

    #[tokio::test]
    async fn action_entries_are_written_once_and_only_with_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(
            dir.path().to_path_buf(),
            Some("r".into()),
            Some("w".into()),
            u64::MAX,
        ));
        let uri = format!("/v1/ac/modules/{}", key(3));
        let module = entry("export const x = 1;");
        let (status, _) = call(&app, Method::PUT, &uri, None, module.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no token");
        let (status, _) = call(&app, Method::PUT, &uri, Some("r"), module.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the read token never writes"
        );
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), module.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        let other = entry("export const x = 2;");
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), other).await;
        assert_eq!(status, StatusCode::CONFLICT, "write once");
        let (status, _) = call(&app, Method::GET, &uri, None, Vec::new()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "reads take the read token"
        );
        for token in ["r", "w"] {
            let (status, body) = call(&app, Method::GET, &uri, Some(token), Vec::new()).await;
            assert_eq!(status, StatusCode::OK, "{token}");
            assert_eq!(body, module, "the first write stands");
        }
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), b"not json".to_vec()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "a body that is no entry is refused before the key is looked at"
        );
        let fresh = format!("/v1/ac/modules/{}", key(4));
        for (body, why) in [
            (b"not json".to_vec(), "an entry is JSON"),
            (b"{\"probe\":1}".to_vec(), "an entry is a CachedModule"),
            (vec![b'['; MAX_AC_BYTES + 1], "bounded"),
        ] {
            let (status, _) = call(&app, Method::PUT, &fresh, Some("w"), body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
        }
        let (status, _) = call(&app, Method::GET, &fresh, Some("r"), Vec::new()).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "nothing landed under the fresh key"
        );
    }

    // The server applies the client's admission gate too: an entry that
    // names a checkout could never be served anywhere, so it is never
    // stored, and a planted one cannot take a key from an honest push.
    #[tokio::test]
    async fn an_entry_that_pins_a_checkout_is_refused_by_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(
            dir.path().to_path_buf(),
            None,
            Some("w".into()),
            u64::MAX,
        ));
        let uri = format!("/v1/ac/modules/{}", key(7));
        let pinned = [
            oj_cache::CachedModule {
                code: "import x from \"/@fs//other/checkout/x.js\";".into(),
                imports: vec!["/@fs//other/checkout/x.js".into()],
                ..Default::default()
            },
            oj_cache::CachedModule {
                code: "export {};".into(),
                watch_files: vec!["/other/checkout/tailwind.config.ts".into()],
                ..Default::default()
            },
            oj_cache::CachedModule {
                code: "export {};".into(),
                require_map: vec![("sib".into(), "/@oj-pkg/6162".into())],
                ..Default::default()
            },
        ];
        for module in &pinned {
            let body = serde_json::to_vec(module).unwrap();
            let (status, _) = call(&app, Method::PUT, &uri, Some("w"), body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{module:?}");
        }
        let (status, _) = call(&app, Method::GET, &uri, None, Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the key is still free");
        assert_eq!(app_state_used(dir.path()), 0, "nothing was stored");
        let relocatable = oj_cache::CachedModule {
            code: "import x from \"/@fs/@mono/packages/x.js\";".into(),
            imports: vec!["/@fs/@mono/packages/x.js".into()],
            fs_allow: vec!["ws:node_modules/dep".into()],
            ..Default::default()
        };
        let body = serde_json::to_vec(&relocatable).unwrap();
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), body).await;
        assert_eq!(status, StatusCode::CREATED, "an honest push takes it");
    }

    fn app_state_used(dir: &Path) -> u64 {
        bytes_under(&dir.join("ac")) + bytes_under(&dir.join("cas"))
    }

    #[tokio::test]
    async fn blobs_are_named_by_their_digest() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(
            dir.path().to_path_buf(),
            None,
            Some("w".into()),
            u64::MAX,
        ));
        let bytes = b"chunk bytes".to_vec();
        let digest = blake3::hash(&bytes).to_hex().to_string();
        let wrong = format!("/v1/cas/{}", key(5));
        let (status, _) = call(&app, Method::PUT, &wrong, Some("w"), bytes.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "a name that is not the digest"
        );
        let right = format!("/v1/cas/{digest}");
        let (status, _) = call(&app, Method::HEAD, &right, None, Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, Method::PUT, &right, Some("w"), bytes.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = call(&app, Method::PUT, &right, Some("w"), bytes.clone()).await;
        assert_eq!(status, StatusCode::OK, "the same bytes again is success");
        let (status, body) = call(&app, Method::GET, &right, None, Vec::new()).await;
        assert_eq!((status, body), (StatusCode::OK, bytes));
        let (status, body) = call(
            &app,
            Method::POST,
            "/v1/cas/missing",
            None,
            serde_json::json!({ "digests": [digest, key(6)] })
                .to_string()
                .into_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let missing: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(missing["missing"], serde_json::json!([key(6)]));
        let (status, _) = call(&app, Method::PUT, &right, None, Vec::new()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // The largest blob the wire takes goes in and comes back whole, through
    // the blocking pool and the streamed body rather than one read on the
    // runtime.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_largest_blob_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let s = state(
            dir.path().to_path_buf(),
            None,
            Some("w".into()),
            MAX_BLOB_BYTES as u64,
        );
        let app = router(Arc::clone(&s));
        let bytes: Vec<u8> = (0..MAX_BLOB_BYTES).map(|i| (i % 251) as u8).collect();
        let digest = blake3::hash(&bytes).to_hex().to_string();
        let uri = format!("/v1/cas/{digest}");
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), bytes.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(s.used_bytes(), MAX_BLOB_BYTES as u64);
        let (status, body) = call(&app, Method::GET, &uri, None, Vec::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body == bytes, "the blob came back changed");
        let mut over = bytes.clone();
        over.push(0);
        let over_digest = blake3::hash(&over).to_hex().to_string();
        let (status, _) = call(
            &app,
            Method::PUT,
            &format!("/v1/cas/{over_digest}"),
            Some("w"),
            over,
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn tokens_compare_whole_and_in_constant_time() {
        assert!(same_token("secret", "secret"));
        assert!(!same_token("secret", "secreT"));
        assert!(!same_token("secre", "secret"));
        assert!(!same_token("secrets", "secret"));
        assert!(!same_token("", "secret"));
        assert!(same_token("", ""));
        // The fold visits every byte: a difference anywhere, not only in
        // the first byte, is found, and no early return exists to time.
        let expected = "a".repeat(64);
        for i in 0..64 {
            let mut guess = expected.clone().into_bytes();
            guess[i] = b'b';
            assert!(!same_token(std::str::from_utf8(&guess).unwrap(), &expected));
        }
    }
}

#[cfg(test)]
mod quota_tests {
    //! What a write token can fill: the byte quota over `ac/` and `cas/`,
    //! counted on boot and kept by every write and purge.
    use super::tests::{call, entry, key};
    use super::*;
    use axum::http::Method;

    #[tokio::test]
    async fn a_put_over_the_quota_is_refused_and_counts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let module = entry("export const x = 1;");
        let quota = module.len() as u64 * 2 + 1;
        let s = state(dir.path().to_path_buf(), None, Some("w".into()), quota);
        let app = router(Arc::clone(&s));
        assert_eq!(s.used_bytes(), 0);
        for n in [1, 2] {
            let uri = format!("/v1/ac/modules/{}", key(n));
            let (status, _) = call(&app, Method::PUT, &uri, Some("w"), module.clone()).await;
            assert_eq!(status, StatusCode::CREATED, "entry {n} fits");
            assert_eq!(s.used_bytes(), module.len() as u64 * n as u64);
        }
        let third = format!("/v1/ac/modules/{}", key(3));
        let (status, _) = call(&app, Method::PUT, &third, Some("w"), module.clone()).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(
            s.used_bytes(),
            module.len() as u64 * 2,
            "a refused write takes no quota"
        );
        let (status, _) = call(&app, Method::GET, &third, None, Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "and lands nothing");
        // A blob is under the same quota as an entry.
        let blob = b"x".to_vec();
        let digest = blake3::hash(&blob).to_hex().to_string();
        let (status, _) = call(
            &app,
            Method::PUT,
            &format!("/v1/cas/{digest}"),
            Some("w"),
            blob,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "one byte still fits");
        assert_eq!(s.used_bytes(), quota);
        // A write that is a conflict costs nothing: the bytes already count.
        let first = format!("/v1/ac/modules/{}", key(1));
        let (status, _) = call(&app, Method::PUT, &first, Some("w"), module.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(s.used_bytes(), quota);
    }

    #[tokio::test]
    async fn the_quota_counts_what_the_dir_already_holds() {
        let dir = tempfile::tempdir().unwrap();
        let module = entry("export const x = 1;");
        {
            let s = state(dir.path().to_path_buf(), None, Some("w".into()), u64::MAX);
            let app = router(s);
            let uri = format!("/v1/ac/modules/{}", key(1));
            let (status, _) = call(&app, Method::PUT, &uri, Some("w"), module.clone()).await;
            assert_eq!(status, StatusCode::CREATED);
            let blob = b"blob".to_vec();
            let digest = blake3::hash(&blob).to_hex().to_string();
            let (status, _) = call(
                &app,
                Method::PUT,
                &format!("/v1/cas/{digest}"),
                Some("w"),
                blob,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        // A file outside ac/ and cas/ (the local store's own entries, when
        // the server is pointed at the per-user dir) is not the wire's.
        std::fs::create_dir_all(dir.path().join("v1/modules")).unwrap();
        std::fs::write(dir.path().join("v1/modules/local.json"), b"x".repeat(100)).unwrap();
        let restarted = state(dir.path().to_path_buf(), None, Some("w".into()), u64::MAX);
        assert_eq!(restarted.used_bytes(), module.len() as u64 + 4);
        let full = state(
            dir.path().to_path_buf(),
            None,
            Some("w".into()),
            module.len() as u64 + 4,
        );
        let app = router(full);
        let uri = format!("/v1/ac/modules/{}", key(2));
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), module).await;
        assert_eq!(
            status,
            StatusCode::INSUFFICIENT_STORAGE,
            "a restart does not reset the quota"
        );
    }

    // The one way an entry leaves: an operator with the write token purges
    // the key, its bytes go back to the quota, and the next push takes it.
    #[tokio::test]
    async fn a_purge_frees_the_key_and_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let module = entry("export const x = 1;");
        let s = state(
            dir.path().to_path_buf(),
            Some("r".into()),
            Some("w".into()),
            module.len() as u64,
        );
        let app = router(Arc::clone(&s));
        let uri = format!("/v1/ac/modules/{}", key(1));
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), module.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        for token in [None, Some("r")] {
            let (status, _) = call(&app, Method::DELETE, &uri, token, Vec::new()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?} cannot purge");
        }
        let (status, _) = call(&app, Method::GET, &uri, Some("r"), Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "still there");
        let (status, _) = call(&app, Method::DELETE, &uri, Some("w"), Vec::new()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(s.used_bytes(), 0);
        let (status, _) = call(&app, Method::GET, &uri, Some("r"), Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, Method::DELETE, &uri, Some("w"), Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "purged once");
        let better = entry("export const x = 2;");
        let (status, _) = call(&app, Method::PUT, &uri, Some("w"), better.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "the key is free again");
        let (_, body) = call(&app, Method::GET, &uri, Some("r"), Vec::new()).await;
        assert_eq!(body, better);
        // Blobs purge the same way.
        let (status, _) = call(&app, Method::DELETE, &uri, Some("w"), Vec::new()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let blob = b"blob".to_vec();
        let digest = blake3::hash(&blob).to_hex().to_string();
        let blob_uri = format!("/v1/cas/{digest}");
        let (status, _) = call(&app, Method::PUT, &blob_uri, Some("w"), blob).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(s.used_bytes(), 4);
        let (status, _) = call(&app, Method::DELETE, &blob_uri, Some("w"), Vec::new()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(s.used_bytes(), 0);
        let (status, _) = call(&app, Method::HEAD, &blob_uri, Some("r"), Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn set_mtime(path: &Path, t: std::time::SystemTime) {
        let f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(t))
            .unwrap();
    }

    // A PUT that crashed mid-write leaves its temp file. At boot an old one
    // is swept before the quota counts the directory; a fresh one may be
    // another server's PUT in flight and is kept.
    #[tokio::test]
    async fn stale_temps_of_crashed_puts_are_swept_at_boot_and_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        let module = entry("export const x = 1;");
        {
            let app = router(state(
                dir.path().to_path_buf(),
                None,
                Some("w".into()),
                u64::MAX,
            ));
            let uri = format!("/v1/ac/modules/{}", key(1));
            let (status, _) = call(&app, Method::PUT, &uri, Some("w"), module.clone()).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let shard = dir.path().join("ac/modules/01");
        let old = shard.join(format!("{}.tmp-1-0-abc", key(2)));
        std::fs::write(&old, vec![b'x'; 1000]).unwrap();
        set_mtime(
            &old,
            std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60),
        );
        let cas = dir.path().join("cas/ab");
        std::fs::create_dir_all(&cas).unwrap();
        let old_blob = cas.join(format!("{}.tmp-1-1-abc", key(0xab)));
        std::fs::write(&old_blob, vec![b'y'; 500]).unwrap();
        set_mtime(
            &old_blob,
            std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60),
        );
        let fresh = shard.join(format!("{}.tmp-1-2-abc", key(3)));
        std::fs::write(&fresh, vec![b'z'; 10]).unwrap();
        let s = state(dir.path().to_path_buf(), None, Some("w".into()), u64::MAX);
        assert!(!old.exists(), "the old temp is swept");
        assert!(!old_blob.exists(), "under cas/ too");
        assert!(fresh.exists(), "a fresh temp is kept");
        assert_eq!(s.used_bytes(), module.len() as u64 + 10);
    }

    // The temp file of a write is created new: a link planted at its name
    // is refused, and its target is never written through.
    #[test]
    fn a_link_planted_at_the_temp_name_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"precious").unwrap();
        let path = dir
            .path()
            .join("ac/modules/01")
            .join(format!("{}.json", key(1)));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let tmp = path.with_extension("tmp-planted");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        assert_eq!(
            write_once_via(&path, &tmp, b"poison"),
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert!(!path.exists(), "nothing was linked into place");
        // The production name has a random part: pid, counter and tag.
        let tag = oj_cache::integrity::temp_tag();
        assert_eq!(tag.split('-').count(), 3, "{tag}");
        assert!(write_once(&path, b"honest").is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), b"honest");
    }

    // The digest list of a missing query is bounded: one over the cap is a
    // bad request, the cap itself is answered.
    #[tokio::test]
    async fn the_missing_query_takes_at_most_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path().to_path_buf(), None, None, u64::MAX));
        let digests = |n: usize| -> Vec<u8> {
            let list: Vec<String> = (0..n).map(|i| format!("{i:064x}")).collect();
            serde_json::json!({ "digests": list })
                .to_string()
                .into_bytes()
        };
        let (status, body) = call(
            &app,
            Method::POST,
            "/v1/cas/missing",
            None,
            digests(MAX_MISSING_DIGESTS),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            answer["missing"].as_array().unwrap().len(),
            MAX_MISSING_DIGESTS
        );
        let (status, _) = call(
            &app,
            Method::POST,
            "/v1/cas/missing",
            None,
            digests(MAX_MISSING_DIGESTS + 1),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

#[cfg(test)]
mod race_tests {
    use super::tests::{entry, key};
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    // Two sandboxes pushing one key at once, many times over: exactly one
    // write is created, the rest are conflicts, what is stored is one
    // writer's whole body, never a mix, and the quota counts that one body.
    #[tokio::test(flavor = "multi_thread")]
    async fn racing_puts_of_one_key_create_it_once_and_whole() {
        let dir = tempfile::tempdir().unwrap();
        let s = state(dir.path().to_path_buf(), None, Some("w".into()), u64::MAX);
        let app = router(Arc::clone(&s));
        let key = "ab".repeat(32);
        let uri = format!("/v1/ac/modules/{key}");
        let bodies: Vec<Vec<u8>> = (0..24)
            .map(|i| {
                serde_json::to_vec(&oj_cache::CachedModule {
                    code: format!("export const x = {i}; // {}", "x".repeat(50_000 + i)),
                    ..Default::default()
                })
                .unwrap()
            })
            .collect();
        let puts = bodies.iter().map(|body| {
            let app = app.clone();
            let uri = uri.clone();
            let body = body.clone();
            tokio::spawn(async move {
                let request = Request::builder()
                    .method(Method::PUT)
                    .uri(&uri)
                    .header(header::AUTHORIZATION, "Bearer w")
                    .body(Body::from(body))
                    .unwrap();
                app.oneshot(request).await.unwrap().status()
            })
        });
        let mut created = 0;
        let mut conflicts = 0;
        for put in puts {
            match put.await.unwrap() {
                StatusCode::CREATED => created += 1,
                StatusCode::CONFLICT => conflicts += 1,
                other => panic!("a racing put answered {other}"),
            }
        }
        assert_eq!((created, conflicts), (1, 23));
        let stored =
            std::fs::read(dir.path().join("ac/modules/ab").join(format!("{key}.json"))).unwrap();
        assert!(
            bodies.contains(&stored),
            "the stored entry is no writer's body"
        );
        assert_eq!(
            s.used_bytes(),
            stored.len() as u64,
            "the losers gave their bytes back"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("ac/modules/ab"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
            .collect();
        assert!(leftovers.is_empty());
        // A body over 2 MiB (axum's default limit) reaches the handler.
        let big = serde_json::to_vec(&oj_cache::CachedModule {
            code: "y".repeat(3 << 20),
            ..Default::default()
        })
        .unwrap();
        let request = Request::builder()
            .method(Method::PUT)
            .uri(format!("/v1/ac/modules/{}", "cd".repeat(32)))
            .header(header::AUTHORIZATION, "Bearer w")
            .body(Body::from(big))
            .unwrap();
        assert_eq!(
            app.oneshot(request).await.unwrap().status(),
            StatusCode::CREATED
        );
    }

    /// [`call`] with the response headers.
    async fn call_with_headers(
        app: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, bytes.to_vec())
    }

    fn digest_of(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    fn digest_header(headers: &HeaderMap) -> Option<String> {
        headers
            .get(DIGEST_HEADER)
            .map(|v| v.to_str().unwrap().to_string())
    }

    // A refused write says which bytes the key holds: the same bytes are a
    // lost race and count for nothing; other bytes are a compile that did
    // not reproduce, counted on the server too, and the first write stands.
    #[tokio::test]
    async fn a_second_writer_is_told_which_bytes_the_key_holds() {
        let dir = tempfile::tempdir().unwrap();
        let server = state(dir.path().to_path_buf(), None, Some("w".into()), u64::MAX);
        let app = router(Arc::clone(&server));
        let uri = format!("/v1/ac/modules/{}", key(7));
        let first = entry("export const x = 1;");
        let (status, headers, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), first.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            digest_header(&headers),
            None,
            "a first write has nothing to compare with"
        );

        let (status, headers, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), first.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            digest_header(&headers).as_deref(),
            Some(digest_of(&first).as_str()),
            "the same bytes lost a race"
        );
        assert_eq!(server.diverged_writes(), 0, "a lost race is no divergence");

        let other = entry("export const x = 2;");
        let (status, headers, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), other.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            digest_header(&headers).as_deref(),
            Some(digest_of(&first).as_str()),
            "the digest is the HELD entry's, not the refused body's"
        );
        assert_eq!(server.diverged_writes(), 1);
        let (status, _, body) = call_with_headers(&app, Method::GET, &uri, None, Vec::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, first, "the first write stands");

        let (status, _, _) = call_with_headers(&app, Method::PUT, &uri, Some("w"), other).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            server.diverged_writes(),
            2,
            "every refusal with other bytes counts"
        );
    }

    // A full quota changes nothing about a conflict: the key is held, so the
    // answer is the 409 with the digest, never a 507.
    #[tokio::test]
    async fn a_conflict_under_a_full_quota_still_names_the_held_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let first = entry("export const x = 1;");
        let server = state(
            dir.path().to_path_buf(),
            None,
            Some("w".into()),
            first.len() as u64,
        );
        let app = router(Arc::clone(&server));
        let uri = format!("/v1/ac/modules/{}", key(8));
        let (status, _, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), first.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, headers, _) = call_with_headers(
            &app,
            Method::PUT,
            &uri,
            Some("w"),
            entry("export const x = 22;"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            digest_header(&headers).as_deref(),
            Some(digest_of(&first).as_str())
        );
        assert_eq!(server.diverged_writes(), 1);
        assert_eq!(
            server.used_bytes(),
            first.len() as u64,
            "a refused write takes no quota"
        );
    }

    // Blobs are addressed by their bytes: a second PUT of a digest can only
    // carry the same bytes (or be refused as a mismatch), so there is
    // nothing to compare and no header.
    #[tokio::test]
    async fn a_blob_written_twice_is_no_divergence() {
        let dir = tempfile::tempdir().unwrap();
        let server = state(dir.path().to_path_buf(), None, Some("w".into()), u64::MAX);
        let app = router(Arc::clone(&server));
        let blob = b"hello store".to_vec();
        let uri = format!("/v1/cas/{}", digest_of(&blob));
        let (status, _, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), blob.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, headers, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), blob).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(digest_header(&headers), None);
        assert_eq!(server.diverged_writes(), 0);
    }

    // The digest comes from the file as it is: an operator's purge between
    // two writers leaves the second a bare 409 (or a 201 once the key is
    // free), never a digest of nothing.
    #[tokio::test]
    async fn a_purged_key_is_free_again_and_the_count_keeps_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let server = state(dir.path().to_path_buf(), None, Some("w".into()), u64::MAX);
        let app = router(Arc::clone(&server));
        let uri = format!("/v1/ac/modules/{}", key(9));
        let first = entry("export const x = 1;");
        let other = entry("export const x = 2;");
        call_with_headers(&app, Method::PUT, &uri, Some("w"), first).await;
        let (status, _, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), other.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _, _) =
            call_with_headers(&app, Method::DELETE, &uri, Some("w"), Vec::new()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, headers, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), other.clone()).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "a purged key takes the next write"
        );
        assert_eq!(digest_header(&headers), None);
        let (status, headers, _) =
            call_with_headers(&app, Method::PUT, &uri, Some("w"), other.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            digest_header(&headers).as_deref(),
            Some(digest_of(&other).as_str())
        );
        assert_eq!(
            server.diverged_writes(),
            1,
            "the one refusal with other bytes"
        );
    }
}
