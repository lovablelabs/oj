// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The oj store's wire (pulp P3): a deliberately boring six-endpoint HTTP
//! substituter, shaped like Metro's store and Nix's substituters had a child.
//!
//! ```text
//! GET  /v1/ac/{ns}/{key}   action-cache entry (modules: the CachedModule JSON)
//! PUT  /v1/ac/{ns}/{key}   write-once: 201, or 409 if present
//! GET  /v1/cas/{blake3}    content-addressed blob
//! HEAD /v1/cas/{blake3}
//! PUT  /v1/cas/{blake3}    write-once; body must match its digest
//! POST /v1/cas/missing     {"digests":[..]} -> {"missing":[..]}
//! ```
//!
//! Write-once entries and split read/write tokens are the CREEP lesson
//! (CVE-2025-36852): in a shared first-write-wins cache with one credential,
//! anyone who can open a PR can poison what main will later hit. Here a PUT
//! can never replace, untrusted consumers hold read-only tokens, and a bad
//! entry costs one key.
//!
//! Auth: `OJ_STORE_READ_TOKEN` (unset = public reads) and
//! `OJ_STORE_WRITE_TOKEN` (unset = writes refused), both bearer tokens.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as AxPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;

const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
const MAX_AC_BYTES: usize = 16 * 1024 * 1024;

pub struct StoreServer {
    dir: PathBuf,
    read_token: Option<String>,
    write_token: Option<String>,
}

/// A server over `dir` with its tokens (`None` read token: public reads;
/// `None` write token: writes refused).
pub(crate) fn state(
    dir: PathBuf,
    read_token: Option<String>,
    write_token: Option<String>,
) -> Arc<StoreServer> {
    Arc::new(StoreServer {
        dir,
        read_token,
        write_token,
    })
}

/// The six endpoints over `state`.
pub(crate) fn router(state: Arc<StoreServer>) -> Router {
    Router::new()
        .route("/v1/ac/{ns}/{key}", get(ac_get).put(ac_put))
        .route("/v1/cas/{hash}", get(cas_get).head(cas_head).put(cas_put))
        .route("/v1/cas/missing", post(cas_missing))
        // axum's default body limit is 2 MiB, under both of ours.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BLOB_BYTES))
        .with_state(state)
}

pub async fn serve(dir: PathBuf, host: &str, port: u16) -> Result<(), String> {
    let state = state(
        dir,
        oj_env::get().knobs.store_read_token.clone(),
        oj_env::get().knobs.store_write_token.clone(),
    );
    std::fs::create_dir_all(&state.dir).map_err(|e| e.to_string())?;
    let app = router(Arc::clone(&state));
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    eprintln!(
        "oj store: serving {} on http://{addr} (reads {}, writes {})",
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

fn can_read(s: &StoreServer, headers: &HeaderMap) -> bool {
    match &s.read_token {
        None => true,
        // The write token also reads: a pusher must be able to probe.
        Some(t) => {
            let b = bearer(headers);
            b == Some(t.as_str())
                || (s.write_token.as_deref().is_some() && b == s.write_token.as_deref())
        }
    }
}

fn can_write(s: &StoreServer, headers: &HeaderMap) -> bool {
    matches!((&s.write_token, bearer(headers)), (Some(t), Some(b)) if b == t)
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

/// Write-once publish: the bytes go to a temp file of this request's own and
/// are hard-linked into place, so a reader never sees a partial entry and
/// two writers of one key cannot mix: the link either creates the name or
/// finds it taken (409), whatever the other writer is doing meanwhile.
fn write_once(path: &Path, bytes: &[u8]) -> Result<(), StatusCode> {
    if path.exists() {
        return Err(StatusCode::CONFLICT);
    }
    let parent = path.parent().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    std::fs::create_dir_all(parent).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(StatusCode::CONFLICT),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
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
    match std::fs::read(&path) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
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
    if body.len() > MAX_AC_BYTES || serde_json::from_slice::<serde_json::Value>(&body).is_err() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    match write_once(&path, &body) {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(code) => code.into_response(),
    }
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
    match std::fs::read(&path) {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn cas_head(
    State(s): State<Arc<StoreServer>>,
    AxPath(hash): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    if !can_read(&s, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match cas_path(&s, &hash) {
        Some(path) if path.is_file() => StatusCode::OK.into_response(),
        Some(_) => StatusCode::NOT_FOUND.into_response(),
        None => StatusCode::BAD_REQUEST.into_response(),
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
    // corrupted upload cannot land under an honest name.
    if blake3::hash(&body).to_hex().to_string() != hash {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    match write_once(&path, &body) {
        Ok(()) => StatusCode::CREATED.into_response(),
        // A CAS conflict is success by definition: identical content.
        Err(StatusCode::CONFLICT) => StatusCode::OK.into_response(),
        Err(code) => code.into_response(),
    }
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
    let missing: Vec<&String> = req
        .digests
        .iter()
        .filter(|h| !matches!(cas_path(&s, h), Some(p) if p.is_file()))
        .collect();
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

    fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    async fn call(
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
        let app = router(state(dir.path().to_path_buf(), None, Some("w".into())));
        let module = serde_json::to_vec(&oj_cache::CachedModule::default()).unwrap();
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
        ));
        let uri = format!("/v1/ac/modules/{}", key(3));
        let module = serde_json::to_vec(&oj_cache::CachedModule {
            code: "export const x = 1;".into(),
            ..Default::default()
        })
        .unwrap();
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
        let other = serde_json::to_vec(&oj_cache::CachedModule {
            code: "export const x = 2;".into(),
            ..Default::default()
        })
        .unwrap();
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
        let (status, _) = call(&app, Method::PUT, &fresh, Some("w"), b"not json".to_vec()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "an entry is JSON");
        let (status, _) = call(
            &app,
            Method::PUT,
            &fresh,
            Some("w"),
            vec![b'['; MAX_AC_BYTES + 1],
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "bounded");
        let (status, _) = call(&app, Method::GET, &fresh, Some("r"), Vec::new()).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "nothing landed under the fresh key"
        );
    }

    #[tokio::test]
    async fn blobs_are_named_by_their_digest() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path().to_path_buf(), None, Some("w".into())));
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
}

#[cfg(test)]
mod race_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    // Two sandboxes pushing one key at once, many times over: exactly one
    // write is created, the rest are conflicts, and what is stored is one
    // writer's whole body, never a mix.
    #[tokio::test(flavor = "multi_thread")]
    async fn racing_puts_of_one_key_create_it_once_and_whole() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path().to_path_buf(), None, Some("w".into())));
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
}
