// SPDX-License-Identifier: MIT

//! Start dev hot updates: the client bundle's DevEngine updates
//! (start_bundle::hot) on their way to the pages, as Vite's bundled dev
//! serves them (server/bundledDev.ts). An update is one `oj:hmr` frame to
//! every page on /@oj-start/hmr, naming the modules the edit changed, the
//! ones whose factory it made stale, and the generation of the rebuild. Each
//! page walks its own graph from there and pulls the code it lacks from
//! /@oj-start/hmr/patch.js, describing what it holds in the request
//! (rolldown's `DevEngine::render_patch`); a lazy `import()` is a pull too.
//! The server keeps no record of what any page holds.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

use crate::ssr_host::percent_decode;

/// Where a page pulls a payload: an update's missing code, a lazy
/// `import()`, a `loadDynamic`. The query describes the page
/// (`ClientHave::parse_query`), plus oj's own keys: `oj_l`, the lazy roots
/// by id, and `oj_s`, the stamp of the document's run.
pub(crate) const PATCH_PATH: &str = "/@oj-start/hmr/patch.js";
/// Where a page posts a query too long for a request line, for a one-use
/// token the pull then carries (`t=<token>`).
pub(crate) const HAVE_PATH: &str = "/@oj-start/hmr/have";
/// The module the client entry imports first, `?t=<tag>`: it sets the tag
/// of the engine that made the bundle, before the bundle's runtime reads it.
pub(crate) const ENGINE_PATH: &str = "/@oj-start/engine.js";

/// The media type of a have-set post, which no plain form and no `no-cors`
/// fetch can send: a page on another origin needs a preflight first.
pub(crate) const HAVE_CONTENT_TYPE: &str = "application/x-rolldown-hmr-have";
/// The longest query a have-set post may carry (about two million module
/// numbers, far more than an app has).
pub(crate) const HAVE_MAX_BYTES: usize = 1024 * 1024;

/// The module at [`ENGINE_PATH`] for the `t` in `query`: the tag is the
/// request's own, so the entry of a bundle restored from the cache gets the
/// tag of the engine that made it. `None` for anything but a tag.
pub(crate) fn engine_module(query: Option<&str>) -> Option<String> {
    let tag = query?.split('&').find_map(|pair| pair.strip_prefix("t="))?;
    (!tag.is_empty() && tag.len() <= 32 && tag.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("globalThis.__ojEngine = \"{tag}\";\nexport {{}};\n"))
}

/// One update for every page, as the dev engine made it
/// (`HmrUpdate::Changed`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Update {
    /// The modules whose own output changed: the seed of each page's walk.
    pub changed_ids: Vec<String>,
    /// Every module stamped at `generation`, whose factory a page drops.
    pub stale_ids: Vec<String>,
    pub generation: u32,
}

/// A frame for the pages.
#[derive(Debug)]
pub(crate) enum Frame {
    /// Text every page's socket sends as it is.
    Text(axum::extract::ws::Utf8Bytes),
    /// An update every page walks (`oj:hmr`): each socket numbers it in its
    /// own sequence as it sends it ([`Push::frame`]), so a page that missed
    /// one sees the gap and reloads.
    Push(Push),
}

#[derive(Debug)]
pub(crate) struct Push {
    pub update: Update,
    /// The change this push is (see [`HotUpdates::changes`]).
    pub change: u64,
}

impl Push {
    /// The frame's text for one socket, as its `seq`th push.
    pub(crate) fn frame(&self, seq: u32) -> String {
        serde_json::json!({
            "type": "oj:hmr",
            "changedIds": self.update.changed_ids,
            "staleIds": self.update.stale_ids,
            "gen": self.update.generation,
            "seq": seq,
            "change": self.change,
        })
        .to_string()
    }
}

/// Tells the editor's gate of files that changed.
pub(crate) type Holder = Arc<dyn Fn(&[String]) + Send + Sync>;
/// Takes a frame for the editor's socket (see [`HotUpdates::tell_editor`]).
pub(crate) type Editor = Arc<dyn Fn(String) + Send + Sync>;

/// Vite's `update` frames for the editor's socket: one per file the pages
/// took in place, as Vite sends one for each watcher event. The editor
/// counts them, reads each stamp as the time the server sent the update and
/// measures its receipt against it.
///
/// The stamps are Vite's: its `handleHMRUpdate` takes one
/// `monotonicDateNow()` as it takes an event up, and the frame it sends once
/// the update is worked out carries that value (server/hmr.ts). So each file
/// is stamped by the HMR clock (`oj_server::hmr_now`, strictly increasing as
/// `monotonicDateNow` is) when the run takes it up ([`EditorUpdate::new`]),
/// and the frames carry those stamps when they go out at once. Ones the
/// gate holds are stamped again at its flush ([`EditorUpdate::taken_now`]):
/// under Vite the editor's gate plugin buffers the watcher events and
/// replays them at the flush, so Vite takes them up, and stamps them, then.
/// Keeping the first stamp, a held update read as the hold: seconds of
/// latency for an update that travelled in milliseconds.
pub(crate) struct EditorUpdate(Vec<(serde_json::Value, u64)>);

impl EditorUpdate {
    /// `updates`: Vite's `js-update`/`css-update` entries, one per file,
    /// unstamped. Each is stamped now, in order. `None` with none.
    pub(crate) fn new(updates: Vec<serde_json::Value>) -> Option<EditorUpdate> {
        (!updates.is_empty()).then(|| EditorUpdate(updates.into_iter().map(stamp_now).collect()))
    }

    /// The same files, taken up now: each stamped again, in order.
    fn taken_now(self) -> EditorUpdate {
        EditorUpdate(
            self.0
                .into_iter()
                .map(|(update, _)| stamp_now(update))
                .collect(),
        )
    }

    /// One frame per file, with its stamp: Vite's `update` payload, marked
    /// as Start's (a page on oj's own client reads this channel too).
    pub(crate) fn frames(self) -> Vec<String> {
        self.0
            .into_iter()
            .map(|(mut update, timestamp)| {
                update["timestamp"] = serde_json::Value::from(timestamp);
                serde_json::json!({ "type": "update", "updates": [update], "ojStart": true })
                    .to_string()
            })
            .collect()
    }
}

fn stamp_now(update: serde_json::Value) -> (serde_json::Value, u64) {
    (update, oj_server::hmr_now())
}

/// How long a posted query waits for the pull that uses it. A pull's GET
/// starts only after its POST answered, and waits in the browser's queue
/// behind other requests, so it can come many seconds later.
const HAVE_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// How many posted queries wait at most, and how much they may hold
/// together: past that a post is refused rather than an older query dropped
/// (its pull would otherwise reload the page).
const HAVE_MAX_QUERIES: usize = 1024;
const HAVE_MAX_TOTAL: usize = 64 * 1024 * 1024;

/// The queries of pulls that were too long for a request line (Vite's
/// `HaveQueryStore`). The page posts such a query first and the pull carries
/// a token instead (`DevRuntime.requestQuery`); a token works once.
#[derive(Default)]
pub(crate) struct HaveQueries {
    queries: Mutex<VecDeque<HaveQuery>>,
}

struct HaveQuery {
    token: String,
    query: String,
    expires: std::time::Instant,
}

impl HaveQueries {
    /// Keeps `query`; its token, or `None` when the store is full.
    pub(crate) fn add(&self, query: String) -> Option<String> {
        let mut queries = self
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = std::time::Instant::now();
        // Every query has the same life, so the oldest expire first.
        while queries.front().is_some_and(|q| q.expires <= now) {
            queries.pop_front();
        }
        let total: usize = queries.iter().map(|q| q.query.len()).sum();
        if queries.len() >= HAVE_MAX_QUERIES || total + query.len() > HAVE_MAX_TOTAL {
            return None;
        }
        let token = new_token();
        queries.push_back(HaveQuery {
            token: token.clone(),
            query,
            expires: now + HAVE_TTL,
        });
        Some(token)
    }

    /// The query kept under `token`, taken out; `None` for a token unknown
    /// or expired.
    pub(crate) fn take(&self, token: &str) -> Option<String> {
        let mut queries = self
            .queries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = std::time::Instant::now();
        let at = queries.iter().position(|q| q.token == token)?;
        let found = queries.remove(at)?;
        (found.expires > now).then_some(found.query)
    }

    /// The query a pull stands for: the kept one when it carries a token
    /// `t`, else itself. `None` when the token is unknown or expired.
    pub(crate) fn resolve(&self, query: &str) -> Option<String> {
        match query.split('&').find_map(|kv| kv.strip_prefix("t=")) {
            Some(token) => self.take(&percent_decode(token)),
            None => Some(query.to_string()),
        }
    }
}

/// A token nobody can guess from the ones before it: two hashes of the
/// clock under keys the process picked at random, in hex.
fn new_token() -> String {
    use std::hash::BuildHasher;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let a = std::collections::hash_map::RandomState::new().hash_one(now);
    let b = std::collections::hash_map::RandomState::new().hash_one(now ^ 0x5bd1_e995);
    format!("{a:016x}{b:016x}")
}

pub(crate) struct HotUpdates {
    tx: broadcast::Sender<Arc<Frame>>,
    /// Updates sent so far. An update outruns the client output (the next
    /// written output carries it), so each one marks that output stale
    /// until an output generated after it is served.
    generation: std::sync::atomic::AtomicU64,
    stale: tokio::sync::watch::Sender<bool>,
    /// Changes sent to the pages in place: one per update and one per style
    /// or route refresh. Each frame carries its change; a page reports the
    /// newest it applied when its socket connects, and one that is behind
    /// reloads ([`HotUpdates::behind`]). A frame goes once, to whoever is
    /// connected: the count is what makes a page that missed one (a socket
    /// that dropped, a document still loading) find out, as the reload count
    /// does for reloads.
    changes: std::sync::atomic::AtomicU64,
    /// The editor's granular HMR gate: while it holds, frames park here
    /// until its flush ([`HotUpdates::release`]). The check and the push share the
    /// lock a release drains under, so a frame is never stranded by a flush
    /// landing between them.
    gate: std::sync::OnceLock<crate::start_reloads::Held>,
    /// Takes the gate's hold for changed files (see [`HotUpdates::hold`]).
    holder: std::sync::OnceLock<Holder>,
    parked: Mutex<Vec<Arc<Frame>>>,
    /// The editor's socket, and the frames for it the gate holds with the
    /// pages' (see [`HotUpdates::tell_editor`]).
    editor: std::sync::OnceLock<Editor>,
    parked_editor: Mutex<Vec<EditorUpdate>>,
    /// The posted queries of long pulls (see [`HAVE_PATH`]).
    have: HaveQueries,
}

impl Default for HotUpdates {
    fn default() -> Self {
        Self::new()
    }
}

impl HotUpdates {
    pub(crate) fn new() -> HotUpdates {
        HotUpdates {
            tx: broadcast::channel(64).0,
            generation: std::sync::atomic::AtomicU64::new(0),
            stale: tokio::sync::watch::Sender::new(false),
            gate: std::sync::OnceLock::new(),
            holder: std::sync::OnceLock::new(),
            parked: Mutex::new(Vec::new()),
            editor: std::sync::OnceLock::new(),
            parked_editor: Mutex::new(Vec::new()),
            changes: std::sync::atomic::AtomicU64::new(0),
            have: HaveQueries::default(),
        }
    }

    /// A new change for the pages, before its frame goes out.
    pub(crate) fn begin_change(&self) -> u64 {
        self.changes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    /// The changes sent so far.
    pub(crate) fn changes(&self) -> u64 {
        self.changes.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether a page that has applied the changes up to `has` missed one.
    /// A page that names none (no hot client, an older document) is never
    /// behind here; the reload count still covers it.
    pub(crate) fn behind(&self, has: Option<u64>) -> bool {
        has.is_some_and(|has| self.changes() > has)
    }

    /// Hold the pages' frames while `held` says the editor's gate holds.
    pub(crate) fn set_gate(&self, held: crate::start_reloads::Held) {
        let _ = self.gate.set(held);
    }

    /// How the bundler's engine tells the gate of the files it saw change.
    pub(crate) fn set_holder(&self, holder: Holder) {
        let _ = self.holder.set(holder);
    }

    /// The engine saw `files` change: the gate, if there is one, holds them.
    pub(crate) fn hold(&self, files: &[String]) {
        if let Some(holder) = self.holder.get() {
            holder(files);
        }
    }

    /// Whether the editor's gate holds the pages' frames now.
    pub(crate) fn held(&self) -> bool {
        self.gate.get().is_some_and(|held| held())
    }

    /// Where frames for the editor go: the socket it reads beside the
    /// pages' (Vite's client channel, which carries its `update` frames).
    pub(crate) fn set_editor(&self, editor: Editor) {
        let _ = self.editor.set(editor);
    }

    /// An update the pages take in place, told to the editor as Vite's
    /// client channel tells it (`update`: its `update` payload). It goes when
    /// the pages' own frames do: at once, or held by the gate until its
    /// flush, and dropped with them when that flush reloads the pages
    /// instead (the reload is what the editor hears then). One frame per
    /// file, stamped as Vite stamps its own ([`EditorUpdate`]).
    pub(crate) fn tell_editor(&self, update: EditorUpdate) {
        let Some(editor) = self.editor.get() else {
            return;
        };
        // The pages' lock: a release drains both lists under it.
        let _parked = self
            .parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.held() {
            self.parked_editor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(update);
        } else {
            update.frames().into_iter().for_each(|frame| editor(frame));
        }
    }

    /// The gate flushed: send what it held, in order. Sent under the lock, so
    /// a frame made after the flush cannot overtake them (a push sequence
    /// gap reloads the page).
    pub(crate) fn release(&self) {
        let mut parked = self
            .parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for frame in parked.drain(..) {
            let _ = self.tx.send(frame);
        }
        let held: Vec<EditorUpdate> = self
            .parked_editor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        if let Some(editor) = self.editor.get() {
            // The flush is when Vite would take these up: all stamped now,
            // before any goes out, as its replayed events are.
            let held: Vec<EditorUpdate> = held.into_iter().map(EditorUpdate::taken_now).collect();
            held.into_iter()
                .flat_map(EditorUpdate::frames)
                .for_each(|frame| editor(frame));
        }
    }

    /// Whether the gate still holds frames for the pages.
    pub(crate) fn has_parked(&self) -> bool {
        !self
            .parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// The gate flushed with a page reload: the parked frames are moot.
    pub(crate) fn discard(&self) {
        let mut parked = self
            .parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        parked.clear();
        self.parked_editor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn send(&self, frame: Frame) {
        let frame = Arc::new(frame);
        let mut parked = self
            .parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.held() {
            parked.push(frame);
        } else {
            let _ = self.tx.send(frame);
        }
    }

    fn send_text(&self, text: String) {
        self.send(Frame::Text(text.into()));
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// An output generated after `generation` updates is now served: fresh,
    /// unless an update went out meanwhile.
    pub(crate) fn served_output_of(&self, generation: u64) {
        self.stale.send_if_modified(|stale| {
            let fresh = self.generation() == generation;
            let changed = *stale && fresh;
            if changed {
                *stale = false;
            }
            changed
        });
    }

    pub(crate) fn stale(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stale.subscribe()
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Arc<Frame>> {
        self.tx.subscribe()
    }

    /// The posted queries of long pulls.
    pub(crate) fn have(&self) -> &HaveQueries {
        &self.have
    }

    /// Every page's stylesheets after an update applied in place: `relink`
    /// re-links the ones it has (a Tailwind sheet's rules follow the sources
    /// the update changed), `add` links the ones it newly imported.
    pub(crate) fn refresh_styles(&self, relink: bool, add: &[String]) {
        let change = self.begin_change();
        self.send_text(
            serde_json::json!({
                "type": "oj:css",
                "relink": relink,
                "add": add,
                "change": change,
            })
            .to_string(),
        );
    }

    /// Every page's routes after an update applied in place to a module that
    /// declares a server function: the router loads its matches again, so a
    /// loader that calls the function shows what the edited handler answers.
    /// The client's copy of such a module holds no handler, and an update
    /// re-runs only the modules whose code changed: the route module is the
    /// same, and nothing else tells the router. Vite re-runs every module of
    /// an edited file, the route's among them, and its accept handler
    /// refreshes the router (`handleRouteUpdate`, `router._refreshRoute`).
    pub(crate) fn refresh_routes(&self) {
        let change = self.begin_change();
        self.send_text(
            serde_json::json!({
                "type": "oj:routes",
                "change": change,
            })
            .to_string(),
        );
    }

    /// An update for every page: announced on every socket (each numbers it
    /// in its sequence), and marking the written client output stale.
    pub(crate) fn push(&self, update: Update) {
        let change = self.begin_change();
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.stale.send_replace(true);
        self.send(Frame::Push(Push { update, change }));
    }
}

/// The hot changes a page has (`h` in its socket's or script's query), when
/// it names them.
pub(crate) fn hot_change_in(query: Option<&str>) -> Option<u64> {
    query?
        .split('&')
        .find_map(|pair| pair.strip_prefix("h="))?
        .parse()
        .ok()
}

/// What a page says on /@oj-start/hmr.
#[derive(Debug, PartialEq)]
pub(crate) enum PageMessage {
    /// The page's runtime id (hmr-runtime.js).
    Client(String),
    /// The page found no boundary for an update (or no code to run it) and
    /// needs a reload.
    ReloadNeeded,
    /// `import.meta.hot.send(event, data)`, the data as JSON.
    Custom { event: String, data: String },
}

pub(crate) fn page_message(text: &str) -> Option<PageMessage> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let field = |k: &str| v.get(k).and_then(|s| s.as_str()).map(str::to_string);
    match v.get("type")?.as_str()? {
        "oj:client" => field("id")
            .filter(|id| !id.is_empty())
            .map(PageMessage::Client),
        "oj:reload-needed" => Some(PageMessage::ReloadNeeded),
        "custom" => Some(PageMessage::Custom {
            event: field("event")?,
            data: v
                .get("data")
                .unwrap_or(&serde_json::Value::Null)
                .to_string(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(changed: &str, generation: u32) -> Update {
        Update {
            changed_ids: vec![changed.into()],
            stale_ids: vec![changed.into(), "src/b.tsx".into()],
            generation,
        }
    }

    fn text(frame: &Frame) -> serde_json::Value {
        match frame {
            Frame::Text(text) => serde_json::from_str(text).unwrap(),
            Frame::Push(push) => serde_json::from_str(&push.frame(1)).unwrap(),
        }
    }

    #[tokio::test]
    async fn a_push_goes_to_every_page_and_each_socket_numbers_it() {
        let hot = HotUpdates::new();
        let mut rx = hot.subscribe();
        hot.push(update("src/a.tsx", 3));
        let frame = rx.recv().await.unwrap();
        let Frame::Push(push) = &*frame else {
            panic!("an update is a push frame");
        };
        let v: serde_json::Value = serde_json::from_str(&push.frame(7)).unwrap();
        assert_eq!(v["type"], "oj:hmr");
        assert_eq!(v["changedIds"], serde_json::json!(["src/a.tsx"]));
        assert_eq!(v["staleIds"], serde_json::json!(["src/a.tsx", "src/b.tsx"]));
        assert_eq!(v["gen"], 3);
        assert_eq!(v["seq"], 7);
        assert_eq!(v["change"], 1);
        // Another socket numbers the same push in its own sequence.
        let again: serde_json::Value = serde_json::from_str(&push.frame(1)).unwrap();
        assert_eq!(again["seq"], 1);
        // The written output is stale until one generated after it is served.
        assert!(*hot.stale().borrow());
        assert_eq!(hot.generation(), 1);
        hot.served_output_of(1);
        assert!(!*hot.stale().borrow());
    }

    #[tokio::test]
    async fn a_style_refresh_tells_every_page_what_to_relink_and_link() {
        let hot = HotUpdates::new();
        let mut rx = hot.subscribe();
        hot.refresh_styles(false, &["/@oj-start/fs/app/src/new.css".to_string()]);
        let v = text(&rx.recv().await.unwrap());
        assert_eq!(v["type"], "oj:css");
        assert_eq!(v["relink"], false);
        assert_eq!(v["add"][0], "/@oj-start/fs/app/src/new.css");
    }

    #[tokio::test]
    async fn a_held_gate_parks_frames_until_its_flush_releases_them_in_order() {
        let hot = HotUpdates::new();
        let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let h = Arc::clone(&held);
        hot.set_gate(Arc::new(move || {
            h.load(std::sync::atomic::Ordering::SeqCst)
        }));
        let mut rx = hot.subscribe();
        hot.push(update("src/a.tsx", 1));
        hot.refresh_styles(true, &[]);
        assert!(
            rx.try_recv().is_err(),
            "nothing reaches the pages while held"
        );
        assert!(hot.has_parked());

        held.store(false, std::sync::atomic::Ordering::SeqCst);
        hot.release();
        let first = text(&rx.recv().await.unwrap());
        let second = text(&rx.recv().await.unwrap());
        assert_eq!(first["type"], "oj:hmr");
        assert_eq!(second["type"], "oj:css");

        // Released, the gate passes frames straight through.
        hot.push(update("src/a.tsx", 2));
        let v = text(&rx.recv().await.unwrap());
        assert_eq!(v["gen"], 2);
        hot.release();
        assert!(
            rx.try_recv().is_err(),
            "a release with nothing parked sends nothing"
        );

        // A flush that reloads the pages drops what was parked.
        held.store(true, std::sync::atomic::Ordering::SeqCst);
        hot.push(update("src/a.tsx", 3));
        held.store(false, std::sync::atomic::Ordering::SeqCst);
        hot.discard();
        hot.release();
        assert!(rx.try_recv().is_err(), "a discarded push reached the page");
    }

    #[tokio::test]
    async fn every_frame_carries_its_change_and_one_update_is_one_change() {
        let hot = HotUpdates::new();
        let mut rx = hot.subscribe();
        hot.push(update("src/a.tsx", 1));
        let v = text(&rx.recv().await.unwrap());
        assert_eq!(v["change"], 1);
        // A style refresh is a change of its own.
        hot.refresh_styles(true, &[]);
        let v = text(&rx.recv().await.unwrap());
        assert_eq!(v["type"], "oj:css");
        assert_eq!(v["change"], 2);
        hot.refresh_routes();
        let v = text(&rx.recv().await.unwrap());
        assert_eq!(v["type"], "oj:routes");
        assert_eq!(v["change"], 3);
        assert_eq!(hot.changes(), 3);
    }

    #[tokio::test]
    async fn a_flush_that_reloads_drops_the_parked_frames_but_counts_them() {
        let hot = HotUpdates::new();
        let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let h = Arc::clone(&held);
        hot.set_gate(Arc::new(move || {
            h.load(std::sync::atomic::Ordering::SeqCst)
        }));
        let mut rx = hot.subscribe();
        hot.push(update("src/a.tsx", 1));
        hot.refresh_styles(true, &[]);
        held.store(false, std::sync::atomic::Ordering::SeqCst);
        hot.discard();
        hot.release();
        assert!(
            rx.try_recv().is_err(),
            "a page reloading onto the change got its frames anyway"
        );
        // The count still moved: a page that reconnects after the reload
        // names the changes its new document has.
        assert_eq!(hot.changes(), 2);
    }

    #[test]
    fn a_page_is_behind_only_when_a_change_it_never_applied_went_out() {
        let hot = HotUpdates::new();
        // A page that names nothing is left to the reload count.
        assert!(!hot.behind(None));
        assert!(!hot.behind(Some(0)));
        let first = hot.begin_change();
        // Rendered before it, or its socket dropped as it went out.
        assert!(hot.behind(Some(0)));
        // Applied it: current.
        assert!(!hot.behind(Some(first)));
        hot.begin_change();
        assert!(hot.behind(Some(first)));
    }

    #[test]
    fn hot_change_parses_from_a_query() {
        assert_eq!(hot_change_in(Some("g=ff-3&h=7")), Some(7));
        assert_eq!(hot_change_in(Some("h=0")), Some(0));
        assert_eq!(hot_change_in(Some("g=ff-3")), None);
        assert_eq!(hot_change_in(Some("h=x")), None);
        assert_eq!(hot_change_in(None), None);
    }

    #[test]
    fn page_messages_parse() {
        assert_eq!(
            page_message(r#"{"type":"oj:client","id":"abc"}"#),
            Some(PageMessage::Client("abc".into()))
        );
        assert_eq!(
            page_message(r#"{"type":"oj:reload-needed","reason":"x"}"#),
            Some(PageMessage::ReloadNeeded)
        );
        assert_eq!(
            page_message(r#"{"type":"custom","event":"app:ping","data":{"n":1}}"#),
            Some(PageMessage::Custom {
                event: "app:ping".into(),
                data: r#"{"n":1}"#.into()
            })
        );
        assert_eq!(
            page_message(r#"{"type":"custom","event":"app:ping"}"#),
            Some(PageMessage::Custom {
                event: "app:ping".into(),
                data: "null".into()
            })
        );
        assert_eq!(page_message(r#"{"type":"custom","data":1}"#), None);
        assert_eq!(page_message(r#"{"type":"oj:client","id":""}"#), None);
        // The page keeps no server record now: nothing to deliver or resend.
        assert_eq!(
            page_message(r#"{"type":"oj:delivered","filename":"hmr_patch_1.js"}"#),
            None
        );
        assert_eq!(page_message("ping"), None);
    }

    // A long pull's query is posted first and taken once by its token; a
    // pull without a token stands for itself.
    #[test]
    fn a_posted_query_is_taken_once_by_its_token() {
        let have = HaveQueries::default();
        let token = have.add("s=1&g=2&e=bAQ".to_string()).unwrap();
        assert!(
            token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "{token}"
        );
        let other = have.add("s=1&g=3".to_string()).unwrap();
        assert_ne!(token, other);
        assert_eq!(
            have.resolve(&format!("t={token}&n=4")).as_deref(),
            Some("s=1&g=2&e=bAQ")
        );
        assert_eq!(have.resolve(&format!("t={token}&n=5")), None, "once");
        assert_eq!(have.resolve("t=nope&n=1"), None);
        assert_eq!(have.resolve("s=1&g=2&n=6").as_deref(), Some("s=1&g=2&n=6"));
        assert_eq!(have.take(&other).as_deref(), Some("s=1&g=3"));
    }

    #[test]
    fn a_full_have_store_refuses_rather_than_drops() {
        let have = HaveQueries::default();
        let big = "x".repeat(HAVE_MAX_TOTAL / 2 + 1);
        assert!(have.add(big.clone()).is_some());
        assert!(have.add(big).is_none(), "over the byte budget");
        assert!(have.add("small".to_string()).is_some());
    }

    // The editor hears of an update when the pages do: at once with no
    // hold, at the flush with one, and not at all when that flush reloads
    // the pages instead (the reload is what it hears then). One frame per
    // file, stamped when taken up: a held one at the flush, not at the hold.
    #[test]
    fn the_editor_hears_an_update_when_the_gate_lets_the_pages_have_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        fn update(path: &str) -> EditorUpdate {
            EditorUpdate::new(vec![serde_json::json!({ "path": path })]).unwrap()
        }
        let hot = HotUpdates::new();
        // No editor socket: nothing to tell, nothing kept.
        hot.tell_editor(update("lost"));
        let frames = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        hot.set_editor({
            let frames = Arc::clone(&frames);
            Arc::new(move |frame| {
                frames
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str(&frame).unwrap())
            })
        });
        let held = Arc::new(AtomicBool::new(false));
        hot.set_gate({
            let held = Arc::clone(&held);
            Arc::new(move || held.load(Ordering::SeqCst))
        });
        let heard = || -> Vec<String> {
            frames
                .lock()
                .unwrap()
                .iter()
                .map(|f| f["updates"][0]["path"].as_str().unwrap().to_string())
                .collect()
        };
        let stamp = |i: usize| {
            frames.lock().unwrap()[i]["updates"][0]["timestamp"]
                .as_u64()
                .unwrap()
        };

        let taken = oj_server::hmr_now();
        let first = update("first");
        let sent = oj_server::hmr_now();
        hot.tell_editor(first);
        assert_eq!(heard(), ["first"], "no hold: at once");
        assert!(
            taken < stamp(0) && stamp(0) < sent,
            "stamped when taken up, not when sent: {taken} {} {sent}",
            stamp(0)
        );
        assert_eq!(frames.lock().unwrap()[0]["ojStart"], true);

        held.store(true, Ordering::SeqCst);
        hot.tell_editor(update("second"));
        hot.tell_editor(update("third"));
        assert_eq!(heard(), ["first"], "held with the pages' frames");
        // The HMR clock never repeats: a stamp above this reading was taken
        // after it, whatever the wall clock does.
        let parked = oj_server::hmr_now();
        held.store(false, Ordering::SeqCst);
        hot.release();
        assert_eq!(
            heard(),
            ["first", "second", "third"],
            "in order, at the flush"
        );
        assert!(
            stamp(1) > parked,
            "stamped again at the flush, not as parked: {} vs {parked}",
            stamp(1)
        );
        assert!(
            stamp(2) > stamp(1),
            "each stamped on its own, by a clock that never repeats: {} {}",
            stamp(1),
            stamp(2)
        );

        // An update of two files: a frame each, each with its own stamp.
        hot.tell_editor(
            EditorUpdate::new(vec![
                serde_json::json!({ "path": "a" }),
                serde_json::json!({ "path": "b" }),
            ])
            .unwrap(),
        );
        assert_eq!(heard(), ["first", "second", "third", "a", "b"]);
        assert!(stamp(4) > stamp(3), "{} {}", stamp(3), stamp(4));
        assert_eq!(
            frames.lock().unwrap()[3]["updates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        frames.lock().unwrap().truncate(3);
        hot.release();
        assert_eq!(heard().len(), 3, "once");

        held.store(true, Ordering::SeqCst);
        hot.tell_editor(update("moot"));
        held.store(false, Ordering::SeqCst);
        hot.discard();
        hot.release();
        assert_eq!(heard().len(), 3, "a flush that reloads drops it");
    }
}
