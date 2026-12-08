// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The viewer bridge (`oj dev --viewer-bridge`): `POST /__oj/execute` runs a
//! snippet in every page whose dev client is connected, over that socket,
//! and answers with what each page returned. The server counts the pages
//! itself and knows when it told one to reload (the gate's flush, an edit
//! to the document), so a snippet sent on the heels of a reload waits for
//! the page to come back instead of landing on one mid-unload. The count
//! rides the gate status (`/__hmr_gate`, `viewerCount`).
//!
//! A viewer is a page running the dev client. A tool on Vite's channel (a
//! `vite-hmr` dial at the root) is not one: it never answers a snippet, and
//! counting it would make every execute wait out its timeout.
//!
//! Execute runs code in every open page, so it is a control surface: served
//! only under the flag, never to a browser or through a proxy (a browser's
//! POST carries `Origin`, a proxy adds `X-Forwarded-Host`), and only from a
//! connection this machine made, since a process here can already edit what
//! the server serves.

use super::*;

pub const EXECUTE_PATH: &str = "/__oj/execute";
/// The custom event the dev client answers with [`EXECUTE_RESULT_EVENT`].
pub const EXECUTE_EVENT: &str = "oj:execute";
pub const EXECUTE_RESULT_EVENT: &str = "oj:execute-result";

pub(crate) const MAX_BODY_BYTES: usize = 64 * 1024;
/// A page's answer value, as JSON, at most: past it the page's answer is a
/// `TooLarge` failure. Under the 1 MiB a tool typically reads of the whole
/// answer, with the envelope's room (the socket's own frame limit is far above).
const MAX_VALUE_BYTES: usize = 512 * 1024;
const MAX_CODE_CHARS: usize = 50 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 1500;
const MAX_TIMEOUT_MS: u64 = 5000;
/// A page told to reload that is not back by then was closed, not reloaded.
const RELOAD_RETURNS_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// The server side of the bridge, one per dev server.
pub struct ViewerBridge {
    /// The connected viewers, by connection number.
    viewers: Mutex<std::collections::BTreeSet<u64>>,
    /// Connections numbered from 1 in the order they opened.
    connections: std::sync::atomic::AtomicU64,
    /// The pages told to reload and not yet replaced, by connection number:
    /// when, and the connection count then. Each is replaced by a connection
    /// opened after it; one not replaced in [`RELOAD_RETURNS_WITHIN`] was
    /// closed instead.
    reloading: Mutex<std::collections::BTreeMap<u64, (std::time::Instant, u64)>>,
    /// The executes in flight, by request id.
    pending: Mutex<HashMap<String, Pending>>,
    /// Woken on every answer and every viewer leaving.
    changed: tokio::sync::Notify,
    requests: std::sync::atomic::AtomicU64,
}

/// An execute in flight: who was asked, and the answers so far, by viewer.
#[derive(Default)]
struct Pending {
    asked: std::collections::BTreeSet<u64>,
    results: std::collections::BTreeMap<u64, serde_json::Value>,
}

/// A connected viewer: its connection counts while this lives.
pub struct Viewer {
    bridge: Arc<ViewerBridge>,
    id: u64,
}

impl Viewer {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The server told this page to reload: an execute waits for it to be
    /// back (a connection opened after this) before it sends.
    pub fn reloading(&self) {
        let seq = self
            .bridge
            .connections
            .load(std::sync::atomic::Ordering::SeqCst);
        self.bridge.forget_expired_marks();
        // The first word stands: a mark made when the reload was decided keeps
        // its count of connections, which a later one would raise.
        self.bridge
            .reloading
            .lock()
            .unwrap()
            .entry(self.id)
            .or_insert((std::time::Instant::now(), seq));
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.bridge.viewers.lock().unwrap().remove(&self.id);
        self.bridge.changed.notify_waiters();
    }
}

/// How a tool asked to run a snippet: the request body, checked.
#[derive(Debug, PartialEq)]
pub struct ExecuteRequest {
    pub code: String,
    pub timeout: std::time::Duration,
}

impl ExecuteRequest {
    /// The body as the tool sent it: a JSON object whose `code` is a
    /// non-empty string of at most 50 KiB, and whose `timeout_ms`, when a
    /// number, is held to 1..=5000 (1500 unsaid).
    pub fn parse(body: &[u8]) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| "invalid_json".to_string())?;
        let Some(object) = value.as_object() else {
            return Err("body must be a JSON object".into());
        };
        let code = match object.get("code") {
            Some(serde_json::Value::String(code)) if !code.trim().is_empty() => code.clone(),
            _ => return Err("code must be a non-empty string".into()),
        };
        if code.chars().count() > MAX_CODE_CHARS {
            return Err(format!("code must be at most {MAX_CODE_CHARS} characters"));
        }
        let timeout_ms = match object.get("timeout_ms").and_then(|t| t.as_f64()) {
            Some(ms) if ms.is_finite() => {
                (ms.trunc() as i64).clamp(1, MAX_TIMEOUT_MS as i64) as u64
            }
            _ => DEFAULT_TIMEOUT_MS,
        };
        Ok(Self {
            code,
            timeout: std::time::Duration::from_millis(timeout_ms),
        })
    }
}

impl Default for ViewerBridge {
    fn default() -> Self {
        Self {
            viewers: Mutex::default(),
            reloading: Mutex::default(),
            connections: std::sync::atomic::AtomicU64::new(0),
            pending: Mutex::default(),
            changed: tokio::sync::Notify::new(),
            requests: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl ViewerBridge {
    /// A page's dev client connected: counted until the returned guard drops.
    pub fn connect(self: &Arc<Self>) -> Viewer {
        // Numbered and listed under one lock: a snapshot of the pages never
        // sees a connection counted as back that it does not list.
        let id = {
            let mut viewers = self.viewers.lock().unwrap();
            let id = self
                .connections
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            viewers.insert(id);
            id
        };
        self.changed.notify_waiters();
        Viewer {
            bridge: Arc::clone(self),
            id,
        }
    }

    /// The pages connected now.
    pub fn viewer_count(&self) -> usize {
        self.viewers.lock().unwrap().len()
    }

    /// How many pages have connected so far: a page that reloads leaves the
    /// count where it was and moves this.
    pub fn connection_seq(&self) -> u64 {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The pages told to reload and not yet replaced (a test's window on the marks).
    pub fn reloading_count(&self) -> usize {
        self.forget_expired_marks();
        self.reloading.lock().unwrap().len()
    }

    /// Every page connected now was told to reload (the gate's flush): marked
    /// here, when the reload is decided, since the frames reach the pages
    /// only after the flush has answered and a snippet may follow at once.
    pub fn reload_all(&self) {
        let seq = self.connections.load(std::sync::atomic::Ordering::SeqCst);
        self.forget_expired_marks();
        let now = std::time::Instant::now();
        let viewers = self.viewers.lock().unwrap();
        let mut reloading = self.reloading.lock().unwrap();
        for id in viewers.iter() {
            reloading.entry(*id).or_insert((now, seq));
        }
    }

    /// Marks past their window go, whoever asks: a server nobody executes
    /// on must not keep one per reload.
    fn forget_expired_marks(&self) {
        self.reloading
            .lock()
            .unwrap()
            .retain(|_, (at, _)| at.elapsed() < RELOAD_RETURNS_WITHIN);
    }

    /// Whether every page told to reload is back: as many connections opened
    /// since the oldest live mark as there are marks. Any new connection
    /// counts (a fresh tab opened meanwhile stands in for a slow reload, which
    /// is then asked mid-unload and shows as timed out: the count cannot tell
    /// them apart). Marks past [`RELOAD_RETURNS_WITHIN`] are forgotten (the
    /// tab was closed), and all of them once they are met.
    pub fn settled(&self) -> bool {
        let mut reloading = self.reloading.lock().unwrap();
        reloading.retain(|_, (at, _)| at.elapsed() < RELOAD_RETURNS_WITHIN);
        let Some(oldest) = reloading.values().map(|(_, seq)| *seq).min() else {
            return true;
        };
        let opened_since = self
            .connections
            .load(std::sync::atomic::Ordering::SeqCst)
            .saturating_sub(oldest);
        if opened_since >= reloading.len() as u64 {
            reloading.clear();
            return true;
        }
        false
    }

    /// When the oldest live mark expires: the latest a settle wait needs to
    /// look again, since nothing wakes it for an expiry.
    fn oldest_mark_expires(&self) -> Option<tokio::time::Instant> {
        self.reloading
            .lock()
            .unwrap()
            .values()
            .map(|(at, _)| tokio::time::Instant::from_std(*at + RELOAD_RETURNS_WITHIN))
            .min()
    }

    /// A viewer's `oj:execute-result`: kept when it answers a request still
    /// in flight with the fields the tool reads (`ok`, `duration_ms`), the
    /// viewer's first answer counting. Anything else is dropped.
    pub fn record(&self, viewer: &Viewer, data: &serde_json::Value) {
        let Some(request_id) = data["request_id"].as_str() else {
            return;
        };
        if !data["ok"].is_boolean() || !data["duration_ms"].is_number() {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        let Some(request) = pending.get_mut(request_id) else {
            return;
        };
        // Only a page that was asked, and its first answer.
        if !request.asked.contains(&viewer.id) || request.results.contains_key(&viewer.id) {
            return;
        }
        let mut result = serde_json::json!({
            "viewer_id": viewer.id.to_string(),
            "ok": data["ok"],
            "duration_ms": data["duration_ms"],
        });
        let value = data
            .get("value")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        // A value past the cap is a failure answer, not a payload the tool
        // (and this server's memory, per request and viewer) has to carry.
        if data["ok"] == true && value.to_string().len() > MAX_VALUE_BYTES {
            result["ok"] = serde_json::Value::Bool(false);
            result["error"] = serde_json::json!({
                "name": "TooLarge",
                "message": format!("the value is over {MAX_VALUE_BYTES} bytes as JSON"),
            });
        } else if data["ok"] == true {
            result["value"] = value;
        } else {
            result["error"] = match data.get("error") {
                Some(error @ serde_json::Value::Object(_)) => error.clone(),
                Some(serde_json::Value::String(message)) => {
                    serde_json::json!({ "message": message })
                }
                Some(other) => serde_json::json!({ "message": other.to_string() }),
                None => serde_json::json!({ "message": "" }),
            };
        }
        request.results.insert(viewer.id, result);
        drop(pending);
        self.changed.notify_waiters();
    }

    /// Runs `request.code` in every viewer connected once the pages told to
    /// reload are back (waited for up to the timeout), through `send` (the
    /// dev client's broadcast), and answers once each has replied or left,
    /// or the timeout is up. `viewer_count` is what was asked;
    /// `timed_out_count` what never answered. No viewer: an empty answer
    /// at once.
    pub async fn execute(
        &self,
        send: &broadcast::Sender<String>,
        request: ExecuteRequest,
    ) -> serde_json::Value {
        let settle_by = tokio::time::Instant::now() + request.timeout;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.settled() {
                break;
            }
            let until = self
                .oldest_mark_expires()
                .map_or(settle_by, |expires| expires.min(settle_by));
            if tokio::time::timeout_at(until, changed).await.is_err() && until >= settle_by {
                break;
            }
        }
        let sequence = self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let request_id = format!("exec-{:x}-{sequence:x}", crate::now_millis());
        let asked: std::collections::BTreeSet<u64> = self.viewers.lock().unwrap().clone();
        let viewer_count = asked.len();
        // `left_count`: asked, then gone before answering (a closed tab, a page
        // that reloaded); `timed_out_count`: still there and silent.
        let answer = |results: Vec<serde_json::Value>, left: usize| {
            serde_json::json!({
                "request_id": request_id,
                "viewer_count": viewer_count,
                "responded_count": results.len(),
                "left_count": left,
                "timed_out_count": viewer_count.saturating_sub(results.len() + left),
                "results": results,
            })
        };
        if viewer_count == 0 {
            return answer(Vec::new(), 0);
        }
        self.pending.lock().unwrap().insert(
            request_id.clone(),
            Pending {
                asked: asked.clone(),
                results: Default::default(),
            },
        );
        // A tool that hangs up (its own timeout) drops this future mid-wait:
        // the entry goes with it, not with the server.
        let in_flight = InFlight {
            bridge: self,
            request_id: request_id.clone(),
        };
        let frame = serde_json::json!({
            "type": "custom",
            "event": EXECUTE_EVENT,
            "data": { "request_id": request_id, "code": request.code },
        });
        let _ = send.send(frame.to_string());
        let deadline = tokio::time::Instant::now() + request.timeout;
        loop {
            // Armed before the check, so an answer landing between the two
            // still wakes the wait.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let done = {
                let pending = self.pending.lock().unwrap();
                let results = &pending[&request_id].results;
                let connected = self.viewers.lock().unwrap();
                asked
                    .iter()
                    .all(|id| results.contains_key(id) || !connected.contains(id))
            };
            if done || tokio::time::timeout_at(deadline, changed).await.is_err() {
                break;
            }
        }
        let results = self
            .pending
            .lock()
            .unwrap()
            .remove(&request_id)
            .map(|request| request.results)
            .unwrap_or_default();
        drop(in_flight);
        let left = {
            let connected = self.viewers.lock().unwrap();
            asked
                .iter()
                .filter(|id| !results.contains_key(id) && !connected.contains(id))
                .count()
        };
        answer(results.into_values().collect(), left)
    }
}

/// An execute in flight: its `pending` entry, removed however the wait ends.
struct InFlight<'a> {
    bridge: &'a ViewerBridge,
    request_id: String,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.bridge.pending.lock().unwrap().remove(&self.request_id);
    }
}

fn json_error(status: StatusCode, error: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "error": error }).to_string(),
    )
        .into_response()
}

/// `POST /__oj/execute`, for a tool on this machine (see the module doc).
pub(crate) async fn serve_execute(
    headers: HeaderMap,
    State(state): State<Arc<ServerState>>,
    body: Bytes,
) -> Response {
    let Some(bridge) = &state.viewer_bridge else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let peer = crate::tls::client_conn().map(|conn| conn.addr.ip());
    if !crate::runtime_env::control_caller(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if body.len() > MAX_BODY_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "too_large");
    }
    let request = match ExecuteRequest::parse(&body) {
        Ok(request) => request,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, &error),
    };
    js_response_json(bridge.execute(&state.reload_tx, request).await)
}

#[cfg(test)]
#[path = "viewer_bridge_tests.rs"]
mod tests;
