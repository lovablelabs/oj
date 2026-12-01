//! How a build writes an output file's URL into a chunk, a sheet or a page:
//! Vite's toOutputFilePathInJS and toOutputFilePathWithoutRuntime. Under
//! the base alone, a client's URL under a relative base resolves from its
//! chunk at runtime and every other is the file joined to the base; with
//! `experimental.renderBuiltUrl` set, the function is asked first, per file
//! and host, and may answer the URL itself, a runtime expression (chunks
//! only), or whether the URL is relative.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use oj_server::plugins::{PluginHost, RenderedUrl};
use rolldown_common::OutputFormat;

use super::{
    encode_uri_path, join_url_segments, relative_to_chunk, relative_url_mechanism, with_base,
    BuiltUrl,
};

/// What the file is to the function: an emitted asset (chunks, their
/// sheets, `?url` files, workers) or a file of the public directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum UrlKind {
    Asset,
    Public,
}

impl UrlKind {
    fn as_str(self) -> &'static str {
        match self {
            UrlKind::Asset => "asset",
            UrlKind::Public => "public",
        }
    }
}

/// The file that writes the URL (Vite's `hostId`/`hostType`): a chunk by
/// its file name, a sheet by Vite's `cssAssetName` (the chunk's name with
/// `.css`, a `?url` sheet's own), a page by its path from the root.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UrlHost<'a> {
    pub id: &'a str,
    pub kind: HostKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum HostKind {
    Js,
    Css,
    Html,
}

impl HostKind {
    fn as_str(self) -> &'static str {
        match self {
            HostKind::Js => "js",
            HostKind::Css => "css",
            HostKind::Html => "html",
        }
    }
}

/// A preload dependency's entry in a chunk's `__vite__mapDeps` table: text,
/// which is quoted, or a runtime expression written as is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DepUrl {
    pub url: String,
    pub runtime: bool,
}

type Question = (String, UrlKind, String, HostKind);

/// One bundle's URL writer (see the module doc): the decoded `base`, the
/// plugin host that holds `experimental.renderBuiltUrl` when the config
/// sets one, and whether this is a server consumer's bundle (`ssr` to the
/// function; its URLs are never relative).
pub(crate) struct BuiltUrls {
    base: String,
    host: Option<Arc<PluginHost>>,
    ssr: bool,
    /// Each answer by its question: the function is pure, and a build asks
    /// the same of a file more than once (a sheet's name in every page).
    answers: Mutex<HashMap<Question, Option<RenderedUrl>>>,
    /// The first failure: the function threw, or answered a runtime
    /// expression where a sheet or a page needs text (Vite throws there).
    /// The sites that ask are synchronous; the build fails on it when done.
    failure: Mutex<Option<String>>,
}

impl std::fmt::Debug for BuiltUrls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltUrls")
            .field("base", &self.base)
            .field("renders", &self.host.is_some())
            .field("ssr", &self.ssr)
            .finish()
    }
}

impl BuiltUrls {
    /// `base` decoded and normalized; `host` is kept only when `render_fn`
    /// (the config's `experimental.renderBuiltUrl` is a function).
    pub(crate) fn new(
        base: &str,
        host: Option<&Arc<PluginHost>>,
        render_fn: bool,
        ssr: bool,
    ) -> Arc<BuiltUrls> {
        Arc::new(BuiltUrls {
            base: base.to_string(),
            host: host.filter(|_| render_fn).cloned(),
            ssr,
            answers: Mutex::new(HashMap::new()),
            failure: Mutex::new(None),
        })
    }

    /// A writer under the base alone.
    pub(crate) fn plain(base: &str, ssr: bool) -> Arc<BuiltUrls> {
        BuiltUrls::new(base, None, false, ssr)
    }

    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    /// Whether `experimental.renderBuiltUrl` is asked.
    pub(crate) fn renders(&self) -> bool {
        self.host.is_some()
    }

    /// The relative-base shortcut (`""` or `"./"`), as toOutputFilePathInJS
    /// reads it; an SSR build's base is never relative.
    fn relative_base(&self) -> bool {
        self.base.is_empty() || self.base == "./"
    }

    /// The failure recorded, if any (see the field).
    pub(crate) fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }

    fn fail(&self, message: String) {
        let mut failure = self.failure.lock().unwrap();
        if failure.is_none() {
            *failure = Some(message);
        }
    }

    /// `experimental.renderBuiltUrl(filename, { hostId, hostType, type, ssr })`,
    /// None where there is no function or it answered nothing. The sites
    /// that ask are synchronous (a rolldown hook's render, a sheet's url()
    /// rewrite); the host answers on the runtime at hand, blocking in place.
    fn ask(
        &self,
        filename: &str,
        kind: UrlKind,
        host_id: &str,
        host_kind: HostKind,
    ) -> Option<RenderedUrl> {
        let host = self.host.as_ref()?;
        let question = (filename.to_string(), kind, host_id.to_string(), host_kind);
        if let Some(answer) = self.answers.lock().unwrap().get(&question) {
            return answer.clone();
        }
        let call = {
            let host = Arc::clone(host);
            let (filename, host_id, ssr) = (filename.to_string(), host_id.to_string(), self.ssr);
            async move {
                host.render_built_url(&filename, kind.as_str(), &host_id, host_kind.as_str(), ssr)
                    .await
            }
        };
        let answer = match block_on_host(call) {
            Ok(answer) => answer,
            Err(e) => {
                self.fail(format!(
                    "experimental.renderBuiltUrl failed for {filename} in {host_id}: {e}"
                ));
                None
            }
        };
        self.answers
            .lock()
            .unwrap()
            .insert(question, answer.clone());
        answer
    }

    /// Vite's toOutputFilePathInJS: `filename`'s URL as `chunk_id` (an
    /// output chunk, `format`, in a worker's own bundle when `is_worker`)
    /// writes it into a string literal.
    pub(crate) fn in_js(
        &self,
        filename: &str,
        kind: UrlKind,
        chunk_id: &str,
        format: OutputFormat,
        is_worker: bool,
    ) -> BuiltUrl {
        let mut relative = self.relative_base();
        match self.ask(filename, kind, chunk_id, HostKind::Js) {
            Some(RenderedUrl::Runtime(runtime)) => return BuiltUrl::Runtime(runtime),
            Some(RenderedUrl::Url(url)) => return BuiltUrl::Text(encode_uri_path(&url)),
            Some(RenderedUrl::Relative(r)) => relative = r,
            None => {}
        }
        if relative && !self.ssr {
            BuiltUrl::Runtime(relative_url_mechanism(
                format,
                is_worker,
                &relative_to_chunk(chunk_id, filename),
            ))
        } else {
            BuiltUrl::Text(encode_uri_path(&join_url_segments(&self.base, filename)))
        }
    }

    /// Vite's toOutputFilePathWithoutRuntime: `filename`'s URL as `host` (a
    /// sheet or a page) writes it, text only. `relative_url` is the URL
    /// from the host (Vite's `toRelative`), `base_url` the file under the
    /// base; the function may pick either, or answer the URL itself. A
    /// runtime answer is a failure (recorded) and the base decides.
    pub(crate) fn as_text(
        &self,
        filename: &str,
        kind: UrlKind,
        host: UrlHost<'_>,
        relative_url: impl FnOnce() -> String,
        base_url: impl FnOnce() -> String,
    ) -> String {
        let mut relative = self.relative_base();
        match self.ask(filename, kind, host.id, host.kind) {
            Some(RenderedUrl::Runtime(runtime)) => self.fail(format!(
                "{{ runtime: \"{runtime}\" }} is not supported for assets in {} files: {filename}",
                host.kind.as_str()
            )),
            Some(RenderedUrl::Url(url)) => return url,
            Some(RenderedUrl::Relative(r)) => relative = r,
            None => {}
        }
        if relative && !self.ssr {
            relative_url()
        } else {
            base_url()
        }
    }

    /// A dependency's entry in `chunk`'s `__vite__mapDeps` table (Vite's
    /// build import analysis, generateBundle): under the base alone, the
    /// file as is (the helper joins the base) or from the chunk under a
    /// relative base; with `renderBuiltUrl`, toOutputFilePathInJS with the
    /// chunk-relative path as `toRelative`, a runtime answer written as is.
    pub(crate) fn preload_dep(&self, dep: &str, chunk: &str) -> DepUrl {
        let relative_to = || relative_to(dep, chunk);
        if !self.renders() {
            return DepUrl {
                url: if self.relative_base() {
                    relative_to()
                } else {
                    dep.to_string()
                },
                runtime: false,
            };
        }
        let mut relative = self.relative_base();
        match self.ask(dep, UrlKind::Asset, chunk, HostKind::Js) {
            Some(RenderedUrl::Runtime(runtime)) => {
                return DepUrl {
                    url: runtime,
                    runtime: true,
                }
            }
            Some(RenderedUrl::Url(url)) => {
                return DepUrl {
                    url,
                    runtime: false,
                }
            }
            Some(RenderedUrl::Relative(r)) => relative = r,
            None => {}
        }
        DepUrl {
            url: if relative && !self.ssr {
                relative_to()
            } else {
                join_url_segments(&self.base, dep)
            },
            runtime: false,
        }
    }
}

/// A page's URL writer: `page` (its path from the root, Vite's `hostId`)
/// writing a file's URL under `page_base` (getBaseInHTML: `./`, `../` per
/// level under a relative base, else the base).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageUrls<'a> {
    pub urls: &'a BuiltUrls,
    pub page: &'a str,
    pub page_base: &'a str,
}

impl PageUrls<'_> {
    pub(crate) fn host(&self) -> UrlHost<'_> {
        UrlHost {
            id: self.page,
            kind: HostKind::Html,
        }
    }

    /// An emitted file's URL from the page (`toOutputAssetFilePath`).
    pub(crate) fn asset(&self, file: &str) -> String {
        self.urls.as_text(
            file,
            UrlKind::Asset,
            self.host(),
            || with_base(file, self.page_base),
            || with_base(file, self.urls.base()),
        )
    }

    /// A public file's URL from the page (`toOutputPublicAssetFilePath`):
    /// `path` is its root-led path (`/pub.png`), which the function sees
    /// without the slash.
    pub(crate) fn public(&self, path: &str) -> String {
        self.urls.as_text(
            path.trim_start_matches('/'),
            UrlKind::Public,
            self.host(),
            || with_base(path, self.page_base),
            || with_base(path, self.urls.base()),
        )
    }
}

/// Vite's toRelativePath (build import analysis): `file` from the directory
/// of `importer`, `./`-led when it does not climb.
pub(crate) fn relative_to(file: &str, importer: &str) -> String {
    let rel = super::relative_chunk_path(importer, file);
    if rel.starts_with('.') {
        rel
    } else {
        format!("./{rel}")
    }
}

/// Waits on a plugin host answer from synchronous code. On a multi-thread
/// runtime (the main one, rolldown's) the call runs as a task of the
/// runtime and this thread blocks on its result, in place (a worker hands
/// its core off first): never a nested `block_on` on this thread, which
/// would share its parker with the task this thread is driving, and that is
/// the build itself when a hook runs on the runtime's `block_on` thread (a
/// chunk finishing elsewhere while the nested wait held the parker took the
/// wakeup, and the build parked for good). Elsewhere a scoped thread drives
/// the future on a runtime of its own.
fn block_on_host<T: Send + 'static>(
    f: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            return tokio::task::block_in_place(|| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                handle.spawn(async move {
                    let _ = tx.send(f.await);
                });
                rx.recv()
                    .unwrap_or_else(|_| Err("renderBuiltUrl: the host call was dropped".into()))
            });
        }
    }
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("renderBuiltUrl: {e}"))?
                    .block_on(f)
            })
            .join()
            .map_err(|_| "renderBuiltUrl: the waiting thread panicked".to_string())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_the_base_alone_a_clients_relative_base_resolves_from_the_chunk() {
        let relative = BuiltUrls::plain("./", false);
        match relative.in_js(
            "assets/a.png",
            UrlKind::Asset,
            "assets/index-h.js",
            OutputFormat::Esm,
            false,
        ) {
            BuiltUrl::Runtime(code) => assert!(
                code.starts_with("new URL('a.png', import.meta.url)"),
                "{code}"
            ),
            BuiltUrl::Text(t) => panic!("text {t}"),
        }
        let server = BuiltUrls::plain("./", true);
        match server.in_js(
            "assets/a.png",
            UrlKind::Asset,
            "assets/index-h.js",
            OutputFormat::Esm,
            false,
        ) {
            BuiltUrl::Text(t) => assert_eq!(t, "./assets/a.png"),
            BuiltUrl::Runtime(code) => panic!("runtime {code}"),
        }
        let under = BuiltUrls::plain("/app/", false);
        match under.in_js(
            "assets/a b.png",
            UrlKind::Asset,
            "assets/index-h.js",
            OutputFormat::Esm,
            false,
        ) {
            BuiltUrl::Text(t) => assert_eq!(t, "/app/assets/a%20b.png"),
            BuiltUrl::Runtime(code) => panic!("runtime {code}"),
        }
        assert!(!under.renders());
        assert!(under.failure().is_none());
    }

    #[test]
    fn text_hosts_take_the_relative_url_only_under_a_relative_client_base() {
        let host = UrlHost {
            id: "index.css",
            kind: HostKind::Css,
        };
        let relative = BuiltUrls::plain("./", false);
        assert_eq!(
            relative.as_text(
                "assets/a.png",
                UrlKind::Asset,
                host,
                || "./a.png".into(),
                || "under".into()
            ),
            "./a.png"
        );
        let under = BuiltUrls::plain("/app/", false);
        assert_eq!(
            under.as_text(
                "assets/a.png",
                UrlKind::Asset,
                host,
                || "rel".into(),
                || "/app/assets/a.png".into()
            ),
            "/app/assets/a.png"
        );
        let page = PageUrls {
            urls: &under,
            page: "nested/index.html",
            page_base: "/app/",
        };
        assert_eq!(page.asset("assets/i.js"), "/app/assets/i.js");
        assert_eq!(page.public("/pub.png"), "/app/pub.png");
    }

    #[test]
    fn preload_deps_are_bare_under_a_base_and_from_the_chunk_under_a_relative_one() {
        let under = BuiltUrls::plain("/app/", false);
        assert_eq!(
            under.preload_dep("assets/lazy-a.js", "assets/index-i.js"),
            DepUrl {
                url: "assets/lazy-a.js".into(),
                runtime: false
            }
        );
        let relative = BuiltUrls::plain("./", false);
        assert_eq!(
            relative
                .preload_dep("assets/lazy-a.js", "assets/index-i.js")
                .url,
            "./lazy-a.js"
        );
        assert_eq!(
            relative_to("assets/x/a.js", "assets/index-i.js"),
            "./x/a.js"
        );
        assert_eq!(relative_to("a.js", "assets/index-i.js"), "../a.js");
    }
}
