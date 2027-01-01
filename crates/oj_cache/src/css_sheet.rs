// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Compiled Tailwind/PostCSS sheets across server starts.
//!
//! A sheet's compile reads its own text, a set of files it declares
//! (PostCSS `dependency` files: the Tailwind config and what it imports, an
//! `@plugin`; `dir-dependency` globs: the content the utilities are scanned
//! from) and files it does not declare, which the caller names (the PostCSS
//! config, the lockfiles, the toolchain packages' package.json). An entry
//! keeps the css with a stamp of every one of those files and the file list
//! of every glob, and
//! holds while all of it reads as it did: a stamped file by size and mtime,
//! then by content when those moved (a checkout touches files it does not
//! change), a glob by the set of files it names (a file added under it is a
//! change with no stamp to miss). The key folds in what the compile reads
//! outside those files: the sheet's text, the root, the mode, the config's
//! path, the compiler module and oj's version (the store's salt).
//!
//! An entry is written only from a compile nothing raced: a stamped file
//! modified at or after the compile started is left unstamped, as a compile
//! could have read either side of the write (webpack's snapshot does the
//! same with its start time). The start is read off the filesystem's own
//! clock ([`SheetStore::clock`]), the one mtimes come from: coarser than the
//! system clock and behind it, so a write in the same tick as the start
//! reads as raced, never as before it. The caller holds its own check for a
//! change its watcher delivered meanwhile.
//!
//! An entry stored from a compile late in a session carries what that
//! session's compiler had gathered: Tailwind keeps the candidates it has seen
//! until its context is rebuilt, so a class since removed from the content
//! stays in the sheet, as it stayed for the session; the next miss compiles
//! fresh.

use std::collections::{BTreeSet, HashMap};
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
    pub text: &'a crate::SourceHash,
    /// Everything else the compile reads outside files: the root (the
    /// stamps name that app's files), the mode, the config's path.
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
    text: String,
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
    mtime: Option<i64>,
    hash: String,
}

/// The files a `dir-dependency` named when the entry was written.
#[derive(Serialize, Deserialize)]
struct GlobSet {
    dir: String,
    glob: String,
    files: Vec<String>,
}

impl Stamp {
    /// Size and mtime now, the hash left for [`Stamp::hashed`].
    fn stat(path: &Path) -> Self {
        let (size, mtime) = match fs::metadata(path) {
            Ok(meta) => (meta.len(), mtime_nanos(&meta)),
            Err(_) => (0, None),
        };
        Stamp {
            path: path.display().to_string(),
            size,
            mtime,
            hash: String::new(),
        }
    }

    /// The content hash: the one `known` recorded for this file when it had
    /// this size and mtime, else read now. The last entry's hashes stand in
    /// for most of a store, which reads the files that moved alone. A
    /// directory (a content entry naming one) has no content of its own:
    /// what it holds is stamped file by file.
    fn hashed(mut self, known: Option<&Stamp>) -> Self {
        let path = Path::new(&self.path);
        self.hash = match known {
            _ if path.is_dir() => DIRECTORY.to_string(),
            Some(k) if k.size == self.size && k.mtime == self.mtime && self.mtime.is_some() => {
                k.hash.clone()
            }
            _ => integrity::file_digest(path),
        };
        self
    }

    /// Size and mtime as recorded, or the content as recorded when they
    /// moved; an absent file stays absent, a directory a directory.
    fn holds(&self) -> bool {
        let path = Path::new(&self.path);
        match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => self.hash == DIRECTORY,
            Ok(meta) => {
                if self.hash == integrity::ABSENT || self.hash == DIRECTORY {
                    return false;
                }
                (meta.len() == self.size && mtime_nanos(&meta) == self.mtime)
                    || integrity::file_digest(path) == self.hash
            }
            Err(_) => self.hash == integrity::ABSENT,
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
            .is_ok_and(|since| mtime >= since.as_nanos() as i64)
    }
}

/// Recorded for a directory.
const DIRECTORY: &str = "dir";

fn mtime_nanos(meta: &fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos() as i64)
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

    /// Now, as the filesystem under the cache stamps it: the `started` a
    /// compile hands to [`SheetStore::store`]. A file written under the
    /// cache directory and its mtime read back; the system clock when the
    /// directory cannot be written (then nothing is stored either).
    /// One probe per process: another server on the root writing the
    /// same file between the write and the read would hand back its later
    /// time. One byte written: a data write is stamped on every filesystem,
    /// a truncation to the same size not on all. With the cache on another
    /// filesystem than the sources (`OJ_CACHE_DIR`), the clocks may differ.
    pub fn clock(&self) -> SystemTime {
        let probe = self.dir.join(format!(".clock-{}", std::process::id()));
        let stamped = fs::create_dir_all(&self.dir)
            .and_then(|()| fs::write(&probe, b"."))
            .and_then(|()| fs::metadata(&probe))
            .and_then(|meta| meta.modified());
        stamped.unwrap_or_else(|_| SystemTime::now())
    }

    /// The sheet as last compiled from these inputs, while every stamped
    /// file and glob reads as it did then; else why not, in a few words.
    /// The stamps are checked first: an edit to a scanned file is the
    /// common miss, one stat each; the globs' walk serves the file added or
    /// removed.
    pub fn lookup(
        &self,
        inputs: &SheetInputs<'_>,
        expand: Expand<'_>,
    ) -> Result<CachedSheet, String> {
        let entry = self.read_entry(inputs.url)?;
        if entry.text != hex(inputs.text) {
            return Err("the sheet's text changed".into());
        }
        if entry.env != inputs.env {
            return Err("the mode or the config path changed".into());
        }
        if let Some(stamp) = entry.stamps.iter().find(|s| !s.holds()) {
            return Err(format!("{} changed", stamp.path));
        }
        for g in &entry.globs {
            if sorted_paths(expand(Path::new(&g.dir), &g.glob)) != g.files {
                return Err(format!("the files under {}/{} changed", g.dir, g.glob));
            }
        }
        Ok(CachedSheet {
            css: entry.css,
            deps: entry.deps,
        })
    }

    /// The entry for `url` as written; a damaged one is removed.
    fn read_entry(&self, url: &str) -> Result<Entry, String> {
        let path = self.entry_path(url);
        if !path.exists() {
            return Err("no entry".into());
        }
        let payload = match integrity::read_self_verified(&path) {
            Ok(p) => p,
            Err(e) => {
                oj_env::log_warn!(
                    "cache",
                    "integrity: {{\"store\":\"css-sheets\",\"entry\":{:?},\"error\":{:?}}}",
                    path.file_name().unwrap_or_default(),
                    e.to_string()
                );
                let _ = fs::remove_file(&path);
                return Err("the entry was damaged".into());
            }
        };
        integrity::parse_json_or_remove(&path, &payload)
            .ok_or_else(|| "the entry did not parse".to_string())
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
        // Stat everything before reading anything: a raced write costs the
        // stats alone. The directories too: a file removed or renamed away
        // during the compile leaves no mtime of its own, and the glob's
        // list, taken now, never names it; its directory's mtime moved.
        let stamps: Vec<Stamp> = files.iter().map(|p| Stamp::stat(p)).collect();
        if stamps.iter().any(|s| s.raced(started)) {
            return false;
        }
        let dirs: BTreeSet<&Path> = files
            .iter()
            .filter_map(|f| f.parent())
            .chain(deps.dirs.iter().map(|(d, _)| d.as_path()))
            .collect();
        if dirs.iter().any(|d| Stamp::stat(d).raced(started)) {
            return false;
        }
        let known: HashMap<String, Stamp> = self
            .read_entry(inputs.url)
            .map(|e| e.stamps.into_iter().map(|s| (s.path.clone(), s)).collect())
            .unwrap_or_default();
        let stamps: Vec<Stamp> = stamps
            .into_iter()
            .map(|s| {
                let k = known.get(&s.path);
                s.hashed(k)
            })
            .collect();
        if fs::create_dir_all(&self.dir).is_err() {
            return false;
        }
        let entry = Entry {
            text: hex(inputs.text),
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

    #[test]
    fn the_clock_is_the_filesystems_and_a_write_in_its_tick_reads_as_raced() {
        let f = fixture();
        let inputs = SheetInputs {
            url: URL,
            text: &source("x"),
            env: "development",
        };
        // Written right after the clock was read: on a coarse filesystem
        // clock the same tick, on a fine one a later nanosecond; raced
        // either way.
        let started = f.store.clock();
        write(&f.root, "src/App.tsx", "italic");
        assert!(!f
            .store
            .store(&inputs, "a{}", &deps(&f.root), &[], started, &expand));
        // The clock, read after the write, is at or past the write's mtime.
        let mtime = std::fs::metadata(f.root.join("src/App.tsx"))
            .unwrap()
            .modified()
            .unwrap();
        assert!(f.store.clock() >= mtime);
    }

    /// A file removed while the compile ran: no mtime to read, and the
    /// glob's list is taken after; its directory's mtime says it moved.
    #[test]
    fn a_file_removed_during_the_compile_is_not_stored() {
        let f = fixture();
        let inputs = SheetInputs {
            url: URL,
            text: &source("x"),
            env: "development",
        };
        write(&f.root, "src/Gone.tsx", "italic");
        // Off the filesystem's clock, as a compile reads it: the removal a
        // moment later is in its tick or after it.
        let started = f.store.clock();
        std::fs::remove_file(f.root.join("src/Gone.tsx")).unwrap();
        assert!(!f
            .store
            .store(&inputs, ".italic{}", &deps(&f.root), &[], started, &expand));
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
    fn a_content_directory_is_stamped_as_one_and_holds() {
        let f = fixture();
        let inputs = SheetInputs {
            url: URL,
            text: &source("x"),
            env: "development",
        };
        let deps = SheetDeps {
            files: vec![f.root.join("src")],
            dirs: vec![],
        };
        assert!(f
            .store
            .store(&inputs, "a{}", &deps, &[], started(), &expand));
        assert!(f.store.lookup(&inputs, &expand).is_ok());
        // A file added inside moves the directory's mtime: still the
        // directory, still a hit (its files are the globs' to stamp).
        std::thread::sleep(Duration::from_millis(20));
        write(&f.root, "src/B.tsx", "x");
        assert!(f.store.lookup(&inputs, &expand).is_ok());
        // Replaced by a file: a change.
        std::fs::remove_dir_all(f.root.join("src")).unwrap();
        write(&f.root, "src", "x");
        assert!(f.store.lookup(&inputs, &expand).is_err());
    }

    fn primed(f: &Fixture) -> SheetInputs<'static> {
        let inputs = SheetInputs {
            url: URL,
            text: Box::leak(Box::new(source("@tailwind utilities;"))),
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
            text: &other,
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
            text: &source("x"),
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
            text: &source("x"),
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
