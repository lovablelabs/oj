// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Compiled Tailwind/PostCSS sheets across server starts.
//!
//! A sheet's compile reads its own text and a set of files it declares:
//! PostCSS `dependency` files (the Tailwind config and what it imports, an
//! `@plugin`), `dir-dependency` globs (the content the utilities are scanned
//! from) and the toolchain packages that ran. An entry keeps the css with a
//! stamp of every one of those files and the file list of every glob, and
//! holds while all of it reads as it did: a stamped file by size and mtime,
//! then by content when those moved (a checkout touches files it does not
//! change), a glob by the set of files it names (a file added under it is a
//! change with no stamp to miss). The key folds in what the compile reads
//! outside those files: the sheet's text, the mode, the config's path, the
//! compiler module and oj's version (the store's salt).
//!
//! An entry is written only from a compile nothing raced: a stamped file
//! modified at or after the compile started is left unstamped, as a compile
//! could have read either side of the write (webpack's snapshot does the
//! same with its start time), and the caller holds its own check for a
//! change its watcher delivered meanwhile.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::integrity;

/// What a compile read besides its own source, as PostCSS reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SheetDeps {
    pub files: Vec<PathBuf>,
    /// `(dir, glob)`: the files under `dir` matching `glob`.
    pub dirs: Vec<(PathBuf, String)>,
}

/// The files under a `dir` matching a `glob`, as the dev server expands a
/// `dir-dependency` for its watcher (no node_modules, no dotfiles).
pub type Expand<'a> = &'a (dyn Fn(&Path, &str) -> Vec<PathBuf> + Sync);

/// The inputs beside the files: what the key is made of.
#[derive(Clone, Copy)]
pub struct SheetInputs<'a> {
    /// The sheet's url, as the server names it (one per import, `?direct`
    /// and `?inline` form).
    pub url: &'a str,
    /// The compiled text's hash (its `@import`s inlined where the server
    /// inlines them, so an import's edit is a text change).
    pub source: &'a crate::SourceHash,
    /// Everything else the compile reads outside files: the mode, the
    /// config's path.
    pub env: &'a str,
}

#[derive(Debug)]
pub struct CachedSheet {
    pub css: String,
    pub deps: SheetDeps,
}

pub struct SheetStore {
    dir: PathBuf,
    salt: String,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    source: String,
    env: String,
    css: String,
    deps: SheetDeps,
    stamps: Vec<Stamp>,
    globs: Vec<GlobSet>,
}

#[derive(Serialize, Deserialize)]
struct Stamp {
    path: String,
    size: u64,
    /// Nanoseconds since the epoch, `None` for a file that was absent.
    mtime: Option<i128>,
    hash: String,
}

/// The files a `dir-dependency` named when the entry was written.
#[derive(Serialize, Deserialize)]
struct GlobSet {
    dir: String,
    glob: String,
    files: Vec<String>,
}

/// Recorded for a file that could not be read, so a later create is a change.
const ABSENT: &str = "-";

impl Stamp {
    fn of(path: &Path) -> Self {
        let (size, mtime) = match fs::metadata(path) {
            Ok(meta) => (meta.len(), mtime_nanos(&meta)),
            Err(_) => (0, None),
        };
        Stamp {
            path: path.display().to_string(),
            size,
            mtime,
            hash: file_digest(path),
        }
    }

    /// Size and mtime as recorded, or the content as recorded when they
    /// moved; an absent file stays absent.
    fn holds(&self) -> bool {
        let path = Path::new(&self.path);
        match fs::metadata(path) {
            Ok(meta) => {
                if self.hash == ABSENT {
                    return false;
                }
                (meta.len() == self.size && mtime_nanos(&meta) == self.mtime)
                    || file_digest(path) == self.hash
            }
            Err(_) => self.hash == ABSENT,
        }
    }

    /// Modified at or after `started`: a compile that began then may have
    /// read either side of the write.
    fn raced(&self, started: SystemTime) -> bool {
        let Some(mtime) = self.mtime else {
            return false;
        };
        started
            .duration_since(SystemTime::UNIX_EPOCH)
            .is_ok_and(|since| mtime >= since.as_nanos() as i128)
    }
}

fn mtime_nanos(meta: &fs::Metadata) -> Option<i128> {
    meta.modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos() as i128)
}

fn file_digest(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => blake3::hash(&bytes).to_hex().to_string(),
        Err(_) => ABSENT.to_string(),
    }
}

impl SheetStore {
    /// `salt` names the compiler: oj's version and the compile module's
    /// hash, so a release with another pipeline reads none of the old entries.
    pub fn new(root: &Path, salt: &str) -> Self {
        Self {
            dir: crate::cache_root(root).join("css-sheets"),
            salt: salt.to_string(),
        }
    }

    /// The sheet as last compiled from these inputs, while every stamped
    /// file and glob reads as it did then; else why not, in a few words.
    pub fn lookup(
        &self,
        inputs: &SheetInputs<'_>,
        expand: Expand<'_>,
    ) -> Result<CachedSheet, String> {
        let path = self.entry_path(inputs.url);
        if !path.exists() {
            return Err("no entry".into());
        }
        let payload = match integrity::read_self_verified(&path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "oj: cache integrity: {{\"store\":\"css-sheets\",\"entry\":{:?},\"error\":{:?}}}",
                    path.file_name().unwrap_or_default(),
                    e.to_string()
                );
                let _ = fs::remove_file(&path);
                return Err("the entry was damaged".into());
            }
        };
        let entry: Entry = integrity::parse_json_or_remove(&path, &payload)
            .ok_or_else(|| "the entry did not parse".to_string())?;
        if entry.source != hex(inputs.source) {
            return Err("the sheet's text changed".into());
        }
        if entry.env != inputs.env {
            return Err("the mode or the config path changed".into());
        }
        for g in &entry.globs {
            if sorted_paths(expand(Path::new(&g.dir), &g.glob)) != g.files {
                return Err(format!("the files under {}/{} changed", g.dir, g.glob));
            }
        }
        if let Some(stamp) = entry.stamps.iter().find(|s| !s.holds()) {
            return Err(format!("{} changed", stamp.path));
        }
        Ok(CachedSheet {
            css: entry.css,
            deps: entry.deps,
        })
    }

    /// Writes the entry, unless a file it would stamp was modified at or
    /// after `started`. `also` is what the compile read without declaring
    /// it: the PostCSS config, the lockfiles, the toolchain's package.json
    /// files. Returns whether it was written.
    pub fn store(
        &self,
        inputs: &SheetInputs<'_>,
        css: &str,
        deps: &SheetDeps,
        also: &[PathBuf],
        started: SystemTime,
        expand: Expand<'_>,
    ) -> bool {
        let mut files: BTreeSet<PathBuf> = also.iter().cloned().collect();
        files.extend(deps.files.iter().cloned());
        let mut globs = Vec::with_capacity(deps.dirs.len());
        for (dir, glob) in &deps.dirs {
            let named = expand(dir, glob);
            files.extend(named.iter().cloned());
            globs.push(GlobSet {
                dir: dir.display().to_string(),
                glob: glob.clone(),
                files: sorted_paths(named),
            });
        }
        let stamps: Vec<Stamp> = files.iter().map(|p| Stamp::of(p)).collect();
        if stamps.iter().any(|s| s.raced(started)) {
            return false;
        }
        if fs::create_dir_all(&self.dir).is_err() {
            return false;
        }
        let entry = Entry {
            source: hex(inputs.source),
            env: inputs.env.to_string(),
            css: css.to_string(),
            deps: deps.clone(),
            stamps,
            globs,
        };
        let path = self.entry_path(inputs.url);
        integrity::write_self_verified(&path, &serde_json::to_vec(&entry).unwrap_or_default())
            .is_ok()
    }

    fn entry_path(&self, url: &str) -> PathBuf {
        let key = crate::hash_nul_joined(&[self.salt.as_bytes(), url.as_bytes()]);
        self.dir.join(format!("{}.json", key.to_hex()))
    }
}

fn hex(hash: &crate::SourceHash) -> String {
    blake3::Hash::from_bytes(*hash).to_hex().to_string()
}

fn sorted_paths(paths: Vec<PathBuf>) -> Vec<String> {
    let mut out: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const URL: &str = "/src/index.css";

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        store: SheetStore,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        write(&root, "src/App.tsx", "underline");
        write(&root, "tailwind.config.js", "module.exports = {}");
        write(&root, "postcss.config.js", "module.exports = {}");
        let store = SheetStore::new(&root, "s1");
        Fixture {
            _dir: dir,
            root,
            store,
        }
    }

    fn write(root: &Path, rel: &str, text: &str) {
        std::fs::write(root.join(rel), text).unwrap();
    }

    /// Files under `dir` with `glob`'s extension, flat, as the dev server's
    /// expansion would name them.
    fn expand(dir: &Path, glob: &str) -> Vec<PathBuf> {
        let ext = glob.rsplit('.').next().unwrap_or("");
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == ext))
            .collect()
    }

    fn source(text: &str) -> crate::SourceHash {
        crate::source_hash(text.as_bytes())
    }

    fn deps(root: &Path) -> SheetDeps {
        SheetDeps {
            files: vec![root.join("tailwind.config.js")],
            dirs: vec![(root.join("src"), "**/*.tsx".into())],
        }
    }

    /// A compile that started a moment ago, after every file was written.
    fn started() -> SystemTime {
        std::thread::sleep(Duration::from_millis(20));
        SystemTime::now()
    }

    fn primed(f: &Fixture) -> SheetInputs<'static> {
        let inputs = SheetInputs {
            url: URL,
            source: Box::leak(Box::new(source("@tailwind utilities;"))),
            env: "development",
        };
        let also = vec![f.root.join("postcss.config.js")];
        assert!(f.store.store(
            &inputs,
            ".underline{}",
            &deps(&f.root),
            &also,
            started(),
            &expand
        ));
        inputs
    }

    #[test]
    fn a_sheet_is_read_back_with_its_deps_while_nothing_changed() {
        let f = fixture();
        let inputs = primed(&f);
        let hit = f.store.lookup(&inputs, &expand).expect("a hit");
        assert_eq!(hit.css, ".underline{}");
        assert_eq!(hit.deps, deps(&f.root));
    }

    #[test]
    fn a_miss_says_why() {
        let f = fixture();
        let inputs = primed(&f);
        write(&f.root, "src/New.tsx", "italic");
        let why = f.store.lookup(&inputs, &expand).unwrap_err();
        assert_eq!(
            why,
            format!(
                "the files under {}/**/*.tsx changed",
                f.root.join("src").display()
            )
        );
        std::fs::remove_file(f.root.join("src/New.tsx")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        write(&f.root, "tailwind.config.js", "module.exports = { x: 1 }");
        let why = f.store.lookup(&inputs, &expand).unwrap_err();
        assert_eq!(
            why,
            format!("{} changed", f.root.join("tailwind.config.js").display())
        );
        let hit = f.store.lookup(
            &SheetInputs {
                url: "/x.css",
                ..inputs
            },
            &expand,
        );
        assert_eq!(hit.unwrap_err(), "no entry");
    }

    #[test]
    fn another_text_mode_or_url_is_another_sheet() {
        let f = fixture();
        let inputs = primed(&f);
        let other = source("@tailwind base;");
        let by_text = SheetInputs {
            source: &other,
            ..inputs
        };
        assert!(f.store.lookup(&by_text, &expand).is_err());
        let by_env = SheetInputs {
            env: "production",
            ..inputs
        };
        assert!(f.store.lookup(&by_env, &expand).is_err());
        let by_url = SheetInputs {
            url: "/src/other.css",
            ..inputs
        };
        assert!(f.store.lookup(&by_url, &expand).is_err());
        assert!(f.store.lookup(&inputs, &expand).is_ok());
    }

    #[test]
    fn an_edit_to_a_scanned_file_a_declared_file_or_an_undeclared_input_misses() {
        for rel in ["src/App.tsx", "tailwind.config.js", "postcss.config.js"] {
            let f = fixture();
            let inputs = primed(&f);
            std::thread::sleep(Duration::from_millis(20));
            write(&f.root, rel, "italic");
            assert!(f.store.lookup(&inputs, &expand).is_err(), "{rel}");
        }
    }

    #[test]
    fn a_touched_file_with_the_same_content_holds_an_edit_of_the_same_size_does_not() {
        let f = fixture();
        let inputs = primed(&f);
        std::thread::sleep(Duration::from_millis(20));
        // A checkout rewrites the file: new mtime, same bytes.
        write(&f.root, "src/App.tsx", "underline");
        assert!(f.store.lookup(&inputs, &expand).is_ok());
        // Same length, other bytes.
        std::thread::sleep(Duration::from_millis(20));
        write(&f.root, "src/App.tsx", "UNDERLINE");
        assert!(f.store.lookup(&inputs, &expand).is_err());
    }

    #[test]
    fn a_file_added_under_or_removed_from_a_glob_misses() {
        let f = fixture();
        let inputs = primed(&f);
        write(&f.root, "src/New.tsx", "italic");
        assert!(f.store.lookup(&inputs, &expand).is_err());
        std::fs::remove_file(f.root.join("src/New.tsx")).unwrap();
        assert!(f.store.lookup(&inputs, &expand).is_ok());
        std::fs::remove_file(f.root.join("src/App.tsx")).unwrap();
        assert!(f.store.lookup(&inputs, &expand).is_err());
    }

    #[test]
    fn a_file_outside_the_glob_is_no_input() {
        let f = fixture();
        let inputs = primed(&f);
        write(&f.root, "src/notes.md", "italic");
        write(&f.root, "README.md", "italic");
        assert!(f.store.lookup(&inputs, &expand).is_ok());
    }

    #[test]
    fn a_declared_file_that_was_absent_misses_once_it_exists() {
        let f = fixture();
        let inputs = SheetInputs {
            url: URL,
            source: &source("x"),
            env: "development",
        };
        let deps = SheetDeps {
            files: vec![f.root.join("tailwind.config.ts")],
            dirs: vec![],
        };
        assert!(f
            .store
            .store(&inputs, "a{}", &deps, &[], started(), &expand));
        assert!(f.store.lookup(&inputs, &expand).is_ok());
        write(&f.root, "tailwind.config.ts", "export default {}");
        assert!(f.store.lookup(&inputs, &expand).is_err());
    }

    #[test]
    fn a_compile_a_write_raced_is_not_stored() {
        let f = fixture();
        let inputs = SheetInputs {
            url: URL,
            source: &source("x"),
            env: "development",
        };
        let started = SystemTime::now();
        std::thread::sleep(Duration::from_millis(20));
        write(&f.root, "src/App.tsx", "italic");
        assert!(!f
            .store
            .store(&inputs, "a{}", &deps(&f.root), &[], started, &expand));
        assert!(f.store.lookup(&inputs, &expand).is_err());
        // The same compile a moment later, nothing written since: stored.
        assert!(f.store.store(
            &inputs,
            "a{}",
            &deps(&f.root),
            &[],
            self::started(),
            &expand
        ));
    }

    #[test]
    fn another_salt_reads_none_of_the_entries() {
        let f = fixture();
        let inputs = primed(&f);
        let other = SheetStore::new(&f.root, "s2");
        assert!(other.lookup(&inputs, &expand).is_err());
    }

    #[test]
    fn a_damaged_entry_is_a_miss_and_is_removed() {
        let f = fixture();
        let inputs = primed(&f);
        let path = f.store.entry_path(URL);
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        assert!(f.store.lookup(&inputs, &expand).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn a_later_store_replaces_the_entry() {
        let f = fixture();
        let inputs = primed(&f);
        std::thread::sleep(Duration::from_millis(20));
        write(&f.root, "src/App.tsx", "italic");
        assert!(f.store.store(
            &inputs,
            ".italic{}",
            &deps(&f.root),
            &[],
            started(),
            &expand
        ));
        assert_eq!(f.store.lookup(&inputs, &expand).unwrap().css, ".italic{}");
    }
}
