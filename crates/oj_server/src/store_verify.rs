// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj store verify`: the store's rebuild-and-compare, Nix's `--check` for
//! module entries. A store entry is keyed by its inputs and holds what the
//! first writer compiled; nothing in the key says a second compile of the
//! same inputs gives the same bytes. This runs the app twice on one store:
//! a first session compiles and persists every module the crawl reaches, a
//! second session hits every entry, recompiles it anyway and compares. A
//! module whose recompile differs is reported with the plugins that ran,
//! and the command fails: a plugin is reading something the key and the
//! trace cannot see (time, randomness, the environment, the network), and
//! what it writes into the store is whatever it produced first.
//!
//! The second session also reports what it could not check: modules the
//! store never shares (a collector plugin's app modules, an entry with too
//! many trace rows), and entries the first session pushed to a substituter
//! that already held other bytes under the same key (another machine's
//! compile of the same inputs, which is the same finding from the wire).

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use oj_cache::CachedModule;

/// What verification found in one session ([`crate::DevServer::verify`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Verification {
    /// Persistent hits recompiled and compared.
    pub checked: usize,
    /// The hits whose recompile differed, one record per module.
    pub diverged: Vec<Divergence>,
}

/// A hit whose recompile differed from the entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Divergence {
    /// The module's served url.
    pub url: String,
    /// What differed, for a person.
    pub detail: String,
    /// The plugins that ran in the session, in chain order: one of them is
    /// impure.
    pub plugins: Vec<String>,
}

impl Verification {
    pub(crate) fn record(&mut self, url: &str, detail: String, plugins: Vec<String>) {
        if self.diverged.iter().any(|d| d.url == url) {
            return;
        }
        self.diverged.push(Divergence {
            url: url.to_string(),
            detail,
            plugins,
        });
    }
}

/// How `fresh` differs from `stored` in what a browser would receive, or
/// None when the two serve the same bytes. Metadata the server keeps for
/// itself (watch files, trace rows) is not compared: two compiles may
/// legitimately read side files in another order.
pub(crate) fn differences(stored: &CachedModule, fresh: &CachedModule) -> Option<String> {
    let mut parts = Vec::new();
    if stored.code != fresh.code {
        let at = first_difference(stored.code.as_bytes(), fresh.code.as_bytes());
        let line = stored.code.as_bytes()[..at.min(stored.code.len())]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1;
        parts.push(format!(
            "code differs from line {line} (stored {} bytes, recompiled {} bytes)",
            stored.code.len(),
            fresh.code.len()
        ));
    }
    if stored.map_json != fresh.map_json {
        parts.push("source map differs".to_string());
    }
    if stored.imports != fresh.imports {
        parts.push("imports differ".to_string());
    }
    if stored.css_exports != fresh.css_exports {
        parts.push("css exports differ".to_string());
    }
    if stored.require_map != fresh.require_map {
        parts.push("require map differs".to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

fn first_difference(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .zip(b)
        .position(|(x, y)| x != y)
        .unwrap_or(a.len().min(b.len()))
}

/// What `oj store verify` runs on.
pub struct VerifyRequest {
    pub root: PathBuf,
    pub config: Option<PathBuf>,
    pub mode: Option<String>,
    pub rolldown: tokio::runtime::Handle,
}

/// The outcome of a verify run: two sessions on one store.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifyRun {
    pub root: PathBuf,
    /// First session: modules the crawl compiled.
    pub compiled: usize,
    /// Whether every entry of the first session reached the store before
    /// the second began (a writer still busy after [`FLUSH_WITHIN`] did not).
    pub persisted: bool,
    /// Second session: modules the crawl served.
    pub modules: usize,
    /// Second session: hits recompiled and compared, and what differed.
    pub verification: Verification,
    /// Entries the first session pushed that the substituter already held
    /// under the same key with other bytes.
    pub wire: Vec<crate::store_remote::Divergence>,
}

/// How long a session may take to finish writing its entries.
pub const FLUSH_WITHIN: Duration = Duration::from_secs(60);

impl VerifyRun {
    /// Modules the second session compiled afresh: entries the store never
    /// shares, so nothing to compare.
    pub fn unshared(&self) -> usize {
        self.modules.saturating_sub(self.verification.checked)
    }

    /// Every hit reproduced, locally and on the wire.
    pub fn passed(&self) -> bool {
        self.verification.diverged.is_empty() && self.wire.is_empty()
    }
}

impl fmt::Display for VerifyRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "oj store verify: {}", self.root.display())?;
        write!(f, "  first session: {} modules compiled", self.compiled)?;
        if !self.persisted {
            write!(f, " (the store was still being written when it ended)")?;
        }
        writeln!(f)?;
        writeln!(
            f,
            "  second session: {} modules, {} served from the store and recompiled, {} compiled afresh (not shareable)",
            self.modules,
            self.verification.checked,
            self.unshared()
        )?;
        for d in &self.verification.diverged {
            write!(f, "  diverged: {}: {}", d.url, d.detail)?;
            if !d.plugins.is_empty() {
                write!(f, " (plugins: {})", d.plugins.join(", "))?;
            }
            writeln!(f)?;
        }
        for w in &self.wire {
            writeln!(
                f,
                "  wire: {}: the substituter holds other bytes under this key (ours {}, theirs {})",
                w.label,
                short(&w.ours),
                short(&w.theirs)
            )?;
        }
        if self.passed() {
            if self.verification.checked == 0 {
                writeln!(
                    f,
                    "  nothing to verify: no module was served from the store"
                )
            } else {
                writeln!(f, "  every hit reproduced")
            }
        } else {
            writeln!(
                f,
                "  {} modules did not reproduce",
                self.verification.diverged.len() + self.wire.len()
            )
        }
    }
}

fn short(digest: &str) -> &str {
    &digest[..digest.len().min(12)]
}

/// Two sessions on the store `OJ_STORE_DIR` names: the first compiles and
/// persists, the second hits and recompiles. The caller has set the store
/// directory (the command does, before the environment snapshot).
pub async fn run(req: VerifyRequest) -> anyhow::Result<VerifyRun> {
    let root = req
        .root
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("app root not found: {}: {e}", req.root.display()))?;
    let session = |verify: bool| crate::DevServer {
        root: root.clone(),
        port: None,
        host: None,
        config: req.config.clone(),
        lazy: false,
        typecheck: false,
        mode: req.mode.clone(),
        store: true,
        verify,
        runtime_env: None,
        rolldown: req.rolldown.clone(),
    };

    let first = session(false).build_app().await?;
    first.crawled().await;
    let compiled = first.served_modules();
    let persisted = first.flush_store(FLUSH_WITHIN).await;
    let wire = match first.remote_store() {
        Some(remote) => {
            remote.flush(FLUSH_WITHIN).await;
            remote.divergences()
        }
        None => Vec::new(),
    };
    close(first).await;

    let second = session(true).build_app().await?;
    second.crawled().await;
    let modules = second.served_modules();
    let verification = second.verification();
    close(second).await;

    Ok(VerifyRun {
        root,
        compiled,
        persisted,
        modules,
        verification,
        wire,
    })
}

async fn close(built: crate::BuiltApp) {
    built.close_watcher();
    if let Some(host) = &built.plugin_host {
        crate::close_plugins(host).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(code: &str) -> CachedModule {
        CachedModule {
            code: code.into(),
            ..Default::default()
        }
    }

    #[test]
    fn identical_entries_have_no_difference() {
        let a = module("export const a = 1;\n");
        assert_eq!(differences(&a, &a.clone()), None);
    }

    #[test]
    fn a_code_difference_names_its_line_and_sizes() {
        let stored = module("const a = 1;\nconst b = 2;\nexport { a, b };\n");
        let fresh = module("const a = 1;\nconst b = 3;\nexport { a, b };\n");
        assert_eq!(
            differences(&stored, &fresh).as_deref(),
            Some("code differs from line 2 (stored 43 bytes, recompiled 43 bytes)")
        );
    }

    #[test]
    fn a_longer_recompile_differs_where_the_stored_code_ends() {
        let stored = module("a\n");
        let fresh = module("a\nb\n");
        assert_eq!(
            differences(&stored, &fresh).as_deref(),
            Some("code differs from line 2 (stored 2 bytes, recompiled 4 bytes)")
        );
    }

    #[test]
    fn served_metadata_counts_and_server_metadata_does_not() {
        let stored = module("x");
        let mut fresh = stored.clone();
        fresh.watch_files.push("/tmp/side.txt".into());
        fresh.trace.push(oj_cache::TraceRow {
            id: "/tmp/side.txt".into(),
            digest: "00".repeat(32),
        });
        assert_eq!(
            differences(&stored, &fresh),
            None,
            "what the server keeps for itself is not what a browser receives"
        );
        fresh.map_json = Some("{}".into());
        fresh.imports.push("/src/b.ts".into());
        fresh.css_exports.push(("a".into(), "_a_1".into()));
        fresh
            .require_map
            .push(("react".into(), "/deps/react.mjs".into()));
        assert_eq!(
            differences(&stored, &fresh).as_deref(),
            Some("source map differs; imports differ; css exports differ; require map differs")
        );
    }

    #[test]
    fn a_module_is_recorded_once_however_often_it_diverges() {
        let mut v = Verification::default();
        v.record("/src/a.ts", "code differs".into(), vec!["p".into()]);
        v.record("/src/a.ts", "code differs again".into(), vec!["p".into()]);
        v.record("/src/b.ts", "imports differ".into(), Vec::new());
        assert_eq!(v.diverged.len(), 2);
        assert_eq!(v.diverged[0].detail, "code differs");
    }

    fn run_with(
        checked: usize,
        diverged: Vec<Divergence>,
        wire: Vec<crate::store_remote::Divergence>,
    ) -> VerifyRun {
        VerifyRun {
            root: PathBuf::from("/app"),
            compiled: 3,
            persisted: true,
            modules: 3,
            verification: Verification { checked, diverged },
            wire,
        }
    }

    #[test]
    fn a_clean_run_passes_and_says_so() {
        let run = run_with(3, Vec::new(), Vec::new());
        assert!(run.passed());
        assert_eq!(run.unshared(), 0);
        let text = run.to_string();
        assert!(text.contains("second session: 3 modules, 3 served from the store and recompiled, 0 compiled afresh"), "{text}");
        assert!(text.ends_with("  every hit reproduced\n"), "{text}");
    }

    #[test]
    fn a_run_with_nothing_shared_passes_but_says_it_verified_nothing() {
        let run = run_with(0, Vec::new(), Vec::new());
        assert!(run.passed());
        assert_eq!(run.unshared(), 3);
        assert!(run.to_string().contains("nothing to verify"), "{run}");
    }

    #[test]
    fn a_divergence_fails_the_run_and_names_the_module_and_its_plugins() {
        let run = run_with(
            3,
            vec![Divergence {
                url: "/src/a.ts".into(),
                detail: "code differs from line 1 (stored 10 bytes, recompiled 11 bytes)".into(),
                plugins: vec!["stamp".into(), "other".into()],
            }],
            Vec::new(),
        );
        assert!(!run.passed());
        let text = run.to_string();
        assert!(
            text.contains("  diverged: /src/a.ts: code differs from line 1 (stored 10 bytes, recompiled 11 bytes) (plugins: stamp, other)\n"),
            "{text}"
        );
        assert!(text.ends_with("  1 modules did not reproduce\n"), "{text}");
    }

    #[test]
    fn a_wire_divergence_fails_the_run_too() {
        let run = run_with(
            3,
            Vec::new(),
            vec![crate::store_remote::Divergence {
                label: "/src/a.ts".into(),
                ours: "a".repeat(64),
                theirs: "b".repeat(64),
            }],
        );
        assert!(!run.passed());
        let text = run.to_string();
        assert!(
            text.contains("  wire: /src/a.ts: the substituter holds other bytes under this key (ours aaaaaaaaaaaa, theirs bbbbbbbbbbbb)\n"),
            "{text}"
        );
    }

    #[test]
    fn an_unfinished_first_session_is_said() {
        let mut run = run_with(3, Vec::new(), Vec::new());
        run.persisted = false;
        assert!(run.to_string().contains("still being written"), "{run}");
    }
}
