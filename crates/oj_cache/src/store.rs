// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The shared content store: cache entries whose keys and artifacts are
//! worktree-independent live here, one directory per user rather than per
//! app, so a second worktree of the same app (or a second app on the same
//! dependencies) starts warm instead of rebuilding content that already
//! exists on this machine.
//!
//! Only a store whose keys and artifacts carry no absolute paths may move
//! here. Everything else stays under the per-app [`crate::cache_root`]:
//! scratch scripts that resolve bare imports relative to where they live,
//! per-root pointer state (`current` files, memo maps), and any artifact
//! that still embeds the app root.
//!
//! The store is a trust boundary: every oj on the machine serves what it
//! finds there without recompiling. So the directory has to be this user's
//! alone, as sshd treats `~/.ssh`: one owned by someone else, or writable by
//! the group or the world, is refused for the whole process, and one oj
//! creates is private (mode 0700).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Bumped when the layout of the shared store changes shape; an older layout
/// is simply a different directory, never misread.
pub const STORE_VERSION: u32 = 1;

/// The shared store directory, or `None` when the store is off (no
/// `OJ_STORE_DIR`, which `oj dev --store` sets for itself and every child)
/// or refused (see [`trusted_store_root_in`]), in which case callers fall
/// back to the per-app `cache_root` and lose sharing, never correctness.
/// Decided once per process: the env is a snapshot, and the directory's
/// ownership is checked when it is first used, not on every call.
pub fn store_root() -> Option<PathBuf> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| trusted_store_root_in(oj_env::get().knobs.store_dir.as_deref()))
        .clone()
}

/// [`store_root`] with the base dir given: the version segment is appended,
/// mirroring `cache_root`. Pure: no check of what is on disk.
pub fn store_root_in(base: Option<&Path>) -> Option<PathBuf> {
    Some(base?.join(format!("v{STORE_VERSION}")))
}

/// [`store_root_in`] for a directory about to be used: the base and the
/// version directory inside it are created private when missing, and an
/// existing one must be a directory this user owns that nobody else can
/// write (on Unix; elsewhere only its existence is checked). Anything else
/// is refused with one line on stderr, and the store is off: a directory
/// another user can write is one they can plant entries and symlinks in.
pub fn trusted_store_root_in(base: Option<&Path>) -> Option<PathBuf> {
    let base = base?;
    let versioned = store_root_in(Some(base))?;
    for dir in [base, versioned.as_path()] {
        if let Err(reason) = ensure_private_dir(dir) {
            eprintln!(
                "oj: store: {} {reason}; the store is off for this process",
                dir.display()
            );
            return None;
        }
    }
    Some(versioned)
}

/// Creates `dir` with mode 0700 when it is missing (its parents with the
/// process umask, like any cache dir), then checks what is there.
fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if fs::symlink_metadata(dir).is_err() {
        if let Some(parent) = dir.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        // Losing the creation to another oj of this user is fine: the
        // check below sees what it made.
        let _ = builder.create(dir);
    }
    let meta = fs::metadata(dir).map_err(|e| format!("cannot be read ({e})"))?;
    if !meta.is_dir() {
        return Err("is not a directory".to_string());
    }
    check_private(&meta)
}

#[cfg(unix)]
fn check_private(meta: &fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid takes no arguments and cannot fail.
    let uid = unsafe { geteuid() };
    if meta.uid() != uid {
        return Err(format!(
            "is owned by uid {}, not this user (uid {uid})",
            meta.uid()
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "is writable by others (mode {:o})",
            meta.mode() & 0o777
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private(_meta: &fs::Metadata) -> Result<(), String> {
    Ok(())
}

/// Root-relative identity for a path under `root`, with forward slashes on
/// every platform: the form that makes a key or artifact mean the same thing
/// in every worktree. A path outside `root` comes back `None`; callers treat
/// that as "not shareable" explicitly rather than silently keying on an
/// absolute path.
pub fn rel_key(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let s = rel.to_string_lossy();
    if std::path::MAIN_SEPARATOR == '/' {
        Some(s.into_owned())
    } else {
        Some(s.replace(std::path::MAIN_SEPARATOR, "/"))
    }
}

/// The workspace root an app belongs to: the FARTHEST ancestor that carries a
/// `node_modules` directory (pnpm/yarn workspaces hoist there), the app itself
/// when no ancestor does. Monorepo files outside the app root get their
/// worktree-independent identity relative to this.
pub fn workspace_root(app: &Path) -> PathBuf {
    let mut best = app.to_path_buf();
    let mut cur = app;
    while let Some(parent) = cur.parent() {
        if parent.join("node_modules").is_dir() {
            best = parent.to_path_buf();
        }
        cur = parent;
    }
    best
}

/// The worktree-independent spelling of a path for hashing into cache keys:
/// `ws:<rel>` under the app root, `mono:<rel>` under the workspace root (the
/// monorepo-sibling case that would otherwise poison a key with a
/// worktree-absolute path), the path verbatim when neither contains it.
pub fn salt_key(root: &Path, workspace: &Path, path: &Path) -> String {
    if let Some(rel) = rel_key(root, path) {
        return format!("ws:{rel}");
    }
    if let Some(rel) = rel_key(workspace, path) {
        return format!("mono:{rel}");
    }
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_root_is_versioned_or_off() {
        assert_eq!(
            store_root_in(Some(Path::new("/shared/oj"))),
            Some(Path::new("/shared/oj").join(format!("v{STORE_VERSION}")))
        );
        assert_eq!(store_root_in(None), None);
    }

    #[test]
    fn rel_key_is_root_relative_or_refused() {
        let root = Path::new("/work/a/app");
        assert_eq!(
            rel_key(root, Path::new("/work/a/app/src/App.tsx")).as_deref(),
            Some("src/App.tsx")
        );
        // Two worktrees, same file: same key.
        assert_eq!(
            rel_key(
                Path::new("/work/b/app"),
                Path::new("/work/b/app/src/App.tsx")
            ),
            rel_key(root, Path::new("/work/a/app/src/App.tsx")),
        );
        // Outside the root is refused, never keyed absolute by accident.
        assert_eq!(rel_key(root, Path::new("/elsewhere/x.ts")), None);
    }

    #[test]
    fn workspace_root_is_the_farthest_node_modules_ancestor() {
        let base = std::env::temp_dir().join(format!("oj-wsroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mono = base.join("mono");
        std::fs::create_dir_all(mono.join("node_modules")).unwrap();
        std::fs::create_dir_all(mono.join("apps/web/node_modules")).unwrap();
        assert_eq!(
            workspace_root(&mono.join("apps/web")),
            mono,
            "farthest wins"
        );
        // No ancestor with node_modules: the app is its own workspace.
        let lone = base.join("lone/app");
        std::fs::create_dir_all(&lone).unwrap();
        assert_eq!(workspace_root(&lone), lone);
    }

    #[test]
    fn salt_key_spellings_are_worktree_independent() {
        let a_root = Path::new("/wt-a/mono/app");
        let a_ws = Path::new("/wt-a/mono");
        let b_root = Path::new("/somewhere/else/b/mono/app");
        let b_ws = Path::new("/somewhere/else/b/mono");
        // In-root, monorepo-sibling, and external: the first two agree across
        // worktrees, the third stays absolute (and so, correctly, disagrees).
        assert_eq!(
            salt_key(a_root, a_ws, Path::new("/wt-a/mono/app/src/x.ts")),
            salt_key(
                b_root,
                b_ws,
                Path::new("/somewhere/else/b/mono/app/src/x.ts")
            ),
        );
        assert_eq!(
            salt_key(
                a_root,
                a_ws,
                Path::new("/wt-a/mono/packages/common/src/index.ts")
            ),
            "mono:packages/common/src/index.ts"
        );
        assert_eq!(
            salt_key(a_root, a_ws, Path::new("/wt-a/mono/packages/x.ts")),
            salt_key(
                b_root,
                b_ws,
                Path::new("/somewhere/else/b/mono/packages/x.ts")
            ),
        );
        assert_eq!(
            salt_key(a_root, a_ws, Path::new("/opt/external/x.ts")),
            "/opt/external/x.ts"
        );
        // A sibling-prefix workspace must not relativize (root + "/" rule).
        assert_eq!(
            salt_key(a_root, a_ws, Path::new("/wt-a/mono2/x.ts")),
            "/wt-a/mono2/x.ts"
        );
    }
}

#[cfg(all(test, unix))]
mod trust_tests {
    //! The store directory is refused unless it is this user's alone.
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn base(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("oj-store-trust-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_missing_store_is_created_private() {
        let base = base("create");
        let root = trusted_store_root_in(Some(&base.join("nested/store"))).unwrap();
        assert_eq!(root, base.join("nested/store/v1"));
        for dir in [base.join("nested/store"), root] {
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{} is private", dir.display());
        }
    }

    #[test]
    fn a_store_others_can_write_is_refused_and_everything_stays_local() {
        let base = base("world-writable");
        let store = base.join("store");
        fs::create_dir_all(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(trusted_store_root_in(Some(&store)), None, "world-writable");
        fs::set_permissions(&store, fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(trusted_store_root_in(Some(&store)), None, "group-writable");
        fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
        let root = trusted_store_root_in(Some(&store)).unwrap();
        // The version dir inside is checked the same way.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            trusted_store_root_in(Some(&store)),
            None,
            "v1 world-writable"
        );
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(trusted_store_root_in(Some(&store)), Some(root.clone()));

        // What a refusal means for the module cache: the shared half is off,
        // reads and writes go to the app's own cache.
        fs::set_permissions(&store, fs::Permissions::from_mode(0o777)).unwrap();
        let shared = trusted_store_root_in(Some(&store)).map(|r| r.join("modules"));
        let cache = crate::PersistentCache::new(base.join("app/.oj-cache/v1"), "0.0.1-test")
            .with_shared(shared);
        let key = cache.disk_key(&crate::module_key(
            &crate::source_hash(b"src"),
            "/src/a.ts",
            "dev",
        ));
        let module = crate::CachedModule {
            code: "export const x = 1;".into(),
            ..Default::default()
        };
        cache.put(&key, &module);
        assert_eq!(cache.get(&key).as_ref(), Some(&module));
        assert!(base.join("app/.oj-cache/v1").join(&key[..2]).is_dir());
        assert!(!root.join("modules").exists(), "nothing reached the store");
    }

    #[test]
    fn a_file_or_a_symlink_in_the_stores_place_is_refused() {
        let base = base("not-a-dir");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("file"), b"").unwrap();
        assert_eq!(trusted_store_root_in(Some(&base.join("file"))), None);
        // A symlink to a directory of this user is a directory of this user.
        fs::create_dir_all(base.join("real")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        assert_eq!(
            trusted_store_root_in(Some(&base.join("link"))),
            Some(base.join("link/v1"))
        );
    }
}
