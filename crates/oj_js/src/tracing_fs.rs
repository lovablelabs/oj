// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A [`FileSystem`] wrapper that records what a plugin looked at (pulp P2):
//! the one seam every fs binding style crosses — `Deno.*` ops, `node:fs` CJS,
//! and named ESM imports alike — so plugin reads the JS-level interposition
//! cannot see still land in the trace. Delegates every operation verbatim.
//! Content reads (`open` with read intent, the `read_file` family) and
//! existence checks (`stat`, `lstat`, `exists`, `realpath`, `read_link`,
//! `is_file`, `is_dir`) are file rows: a check's answer is as much an input
//! as a file's bytes, and the row's semantics already cover both directions
//! (a missing file is a digest-less row, a present one its digest).
//! Directory listings (`read_dir`) are directory rows, kept apart because
//! their digest is of the listing, not of any bytes.
//!
//! Generated against deno_fs 0.169.0's trait surface; `cargo test
//! -p oj_js tracing_fs` carries a coverage guard that fails when a
//! deno_runtime bump changes the method set, so a new read path can never
//! silently bypass the recorder.

use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;

use deno_runtime::deno_fs::FileSystem;
use deno_runtime::deno_fs::FsDirEntry;
use deno_runtime::deno_fs::FsFileType;
use deno_runtime::deno_fs::FsReadDirRc;
use deno_runtime::deno_fs::OpenOptions;
use deno_runtime::deno_fs::RealFs;
use deno_runtime::deno_io::fs::File;
use deno_runtime::deno_io::fs::FsResult;
use deno_runtime::deno_io::fs::FsStat;
use deno_runtime::deno_io::fs::FsStatFs;
use deno_runtime::deno_permissions::CheckedPath;
use deno_runtime::deno_permissions::CheckedPathBuf;

/// Shared sink for recorded reads. The plugin host opens an action window
/// around each hook dispatch; every content read that lands while a window
/// is open is charged to EVERY open window (sound over-approximation: hooks
/// interleave on one isolate, so Rust-side attribution is impossible — the
/// JS-side AsyncLocalStorage buckets carry the precise attribution, and this
/// log is the safety net for reads they cannot see).
///
/// Off by default: a host whose outputs are never persisted (no store) opens
/// no window, and a read then costs one relaxed atomic load, no lock.
#[derive(Debug, Default)]
pub struct ReadLog {
    windows: Mutex<std::collections::HashMap<u64, Window>>,
    next: std::sync::atomic::AtomicU64,
    /// Windows open now: the hot path's cheap "nothing to do" check.
    open: std::sync::atomic::AtomicUsize,
    enabled: std::sync::atomic::AtomicBool,
}

/// The window id `begin` hands out while tracing is off: nothing to finish.
const NO_WINDOW: u64 = u64::MAX;

/// What one open window has seen so far.
#[derive(Debug, Default)]
struct Window {
    files: std::collections::HashSet<PathBuf>,
    dirs: std::collections::HashSet<PathBuf>,
}

/// What a window saw by the time it was finished: files whose bytes or
/// existence the isolate looked at, and directories it listed. Paths are
/// absolute (a relative one is resolved against the process cwd when it is
/// recorded, the cwd the isolate's op used).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
}

impl Reads {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }
}

/// A recorded path, as the trace rows tell them apart.
#[derive(Clone, Copy)]
enum Kind {
    File,
    Dir,
}

impl ReadLog {
    /// Whether windows open at all. Only a server that persists what the
    /// plugins produce needs the trace; everyone else keeps the fast path.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, std::sync::atomic::Ordering::Release);
    }

    pub fn begin(&self) -> u64 {
        if !self.enabled.load(std::sync::atomic::Ordering::Acquire) {
            return NO_WINDOW;
        }
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut windows = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        windows.insert(id, Default::default());
        self.open
            .store(windows.len(), std::sync::atomic::Ordering::Release);
        id
    }

    pub fn finish(&self, id: u64) -> Reads {
        if id == NO_WINDOW {
            return Reads::default();
        }
        let mut windows = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        let seen = windows.remove(&id);
        self.open
            .store(windows.len(), std::sync::atomic::Ordering::Release);
        seen.map(|w| Reads {
            files: w.files.into_iter().collect(),
            dirs: w.dirs.into_iter().collect(),
        })
        .unwrap_or_default()
    }

    /// A file whose bytes or existence the isolate looked at.
    fn record(&self, path: &Path) {
        self.record_as(Kind::File, path);
    }

    /// A directory the isolate listed.
    fn record_dir(&self, path: &Path) {
        self.record_as(Kind::Dir, path);
    }

    fn record_as(&self, kind: Kind, path: &Path) {
        if self.open.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return;
        }
        let mut windows = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        if windows.is_empty() {
            return;
        }
        // The op resolved a relative path against the process cwd; the
        // server that digests the row may run from another directory.
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(path),
                Err(_) => path.to_path_buf(),
            }
        };
        for w in windows.values_mut() {
            match kind {
                Kind::File => w.files.insert(path.clone()),
                Kind::Dir => w.dirs.insert(path.clone()),
            };
        }
    }
}

/// Whether an open reads the file or probes it: a write-only or append
/// open makes bytes rather than depending on them (a plugin's log line
/// during its transform is not an input of its output).
fn looks_at(options: &OpenOptions) -> bool {
    options.read || !(options.write || options.append)
}

#[derive(Debug)]
pub struct TracingFs {
    inner: RealFs,
    log: Arc<ReadLog>,
}

impl TracingFs {
    pub fn new(log: Arc<ReadLog>) -> Self {
        Self { inner: RealFs, log }
    }

    fn record(&self, path: &Path) {
        self.log.record(path);
    }

    fn record_dir(&self, path: &Path) {
        self.log.record_dir(path);
    }
}

#[async_trait::async_trait(?Send)]
impl FileSystem for TracingFs {
    fn cwd(&self) -> FsResult<PathBuf> {
        self.inner.cwd()
    }

    fn tmp_dir(&self) -> FsResult<PathBuf> {
        self.inner.tmp_dir()
    }

    fn chdir(&self, path: &CheckedPath) -> FsResult<()> {
        self.inner.chdir(path)
    }

    fn umask(&self, mask: Option<u32>) -> FsResult<u32> {
        self.inner.umask(mask)
    }

    fn open_sync(&self, path: &CheckedPath, options: OpenOptions) -> FsResult<Rc<dyn File>> {
        if looks_at(&options) {
            self.record(path.as_ref());
        }
        self.inner.open_sync(path, options)
    }

    async fn open_async<'a>(
        &'a self,
        path: CheckedPathBuf,
        options: OpenOptions,
    ) -> FsResult<Rc<dyn File>> {
        if looks_at(&options) {
            self.record(path.as_ref());
        }
        self.inner.open_async(path, options).await
    }

    fn mkdir_sync(&self, path: &CheckedPath, recursive: bool, mode: Option<u32>) -> FsResult<()> {
        self.inner.mkdir_sync(path, recursive, mode)
    }

    async fn mkdir_async(
        &self,
        path: CheckedPathBuf,
        recursive: bool,
        mode: Option<u32>,
    ) -> FsResult<()> {
        self.inner.mkdir_async(path, recursive, mode).await
    }

    #[cfg(unix)]
    fn chmod_sync(&self, path: &CheckedPath, mode: u32) -> FsResult<()> {
        self.inner.chmod_sync(path, mode)
    }

    #[cfg(not(unix))]
    fn chmod_sync(&self, path: &CheckedPath, mode: i32) -> FsResult<()> {
        self.inner.chmod_sync(path, mode)
    }

    #[cfg(unix)]
    async fn chmod_async(&self, path: CheckedPathBuf, mode: u32) -> FsResult<()> {
        self.inner.chmod_async(path, mode).await
    }

    #[cfg(not(unix))]
    async fn chmod_async(&self, path: CheckedPathBuf, mode: i32) -> FsResult<()> {
        self.inner.chmod_async(path, mode).await
    }

    fn chown_sync(&self, path: &CheckedPath, uid: Option<u32>, gid: Option<u32>) -> FsResult<()> {
        self.inner.chown_sync(path, uid, gid)
    }

    async fn chown_async(
        &self,
        path: CheckedPathBuf,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> FsResult<()> {
        self.inner.chown_async(path, uid, gid).await
    }

    fn lchmod_sync(&self, path: &CheckedPath, mode: u32) -> FsResult<()> {
        self.inner.lchmod_sync(path, mode)
    }

    async fn lchmod_async(&self, path: CheckedPathBuf, mode: u32) -> FsResult<()> {
        self.inner.lchmod_async(path, mode).await
    }

    fn lchown_sync(&self, path: &CheckedPath, uid: Option<u32>, gid: Option<u32>) -> FsResult<()> {
        self.inner.lchown_sync(path, uid, gid)
    }

    async fn lchown_async(
        &self,
        path: CheckedPathBuf,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> FsResult<()> {
        self.inner.lchown_async(path, uid, gid).await
    }

    fn remove_sync(&self, path: &CheckedPath, recursive: bool) -> FsResult<()> {
        self.inner.remove_sync(path, recursive)
    }

    async fn remove_async(&self, path: CheckedPathBuf, recursive: bool) -> FsResult<()> {
        self.inner.remove_async(path, recursive).await
    }

    fn copy_file_sync(&self, oldpath: &CheckedPath, newpath: &CheckedPath) -> FsResult<()> {
        self.inner.copy_file_sync(oldpath, newpath)
    }

    async fn copy_file_async(
        &self,
        oldpath: CheckedPathBuf,
        newpath: CheckedPathBuf,
    ) -> FsResult<()> {
        self.inner.copy_file_async(oldpath, newpath).await
    }

    fn cp_sync(&self, path: &CheckedPath, new_path: &CheckedPath) -> FsResult<()> {
        self.inner.cp_sync(path, new_path)
    }

    async fn cp_async(&self, path: CheckedPathBuf, new_path: CheckedPathBuf) -> FsResult<()> {
        self.inner.cp_async(path, new_path).await
    }

    fn stat_sync(&self, path: &CheckedPath) -> FsResult<FsStat> {
        self.record(path.as_ref());
        self.inner.stat_sync(path)
    }

    async fn stat_async(&self, path: CheckedPathBuf) -> FsResult<FsStat> {
        self.record(path.as_ref());
        self.inner.stat_async(path).await
    }

    fn lstat_sync(&self, path: &CheckedPath) -> FsResult<FsStat> {
        self.record(path.as_ref());
        self.inner.lstat_sync(path)
    }

    async fn lstat_async(&self, path: CheckedPathBuf) -> FsResult<FsStat> {
        self.record(path.as_ref());
        self.inner.lstat_async(path).await
    }

    fn statfs_sync(&self, path: &CheckedPath, bigint: bool) -> FsResult<FsStatFs> {
        self.inner.statfs_sync(path, bigint)
    }

    async fn statfs_async(&self, path: CheckedPathBuf, bigint: bool) -> FsResult<FsStatFs> {
        self.inner.statfs_async(path, bigint).await
    }

    fn realpath_sync(&self, path: &CheckedPath) -> FsResult<PathBuf> {
        self.record(path.as_ref());
        self.inner.realpath_sync(path)
    }

    async fn realpath_async(&self, path: CheckedPathBuf) -> FsResult<PathBuf> {
        self.record(path.as_ref());
        self.inner.realpath_async(path).await
    }

    fn read_dir_sync(&self, path: &CheckedPath) -> FsResult<Vec<FsDirEntry>> {
        self.record_dir(path.as_ref());
        self.inner.read_dir_sync(path)
    }

    async fn read_dir_async(&self, path: CheckedPathBuf) -> FsResult<FsReadDirRc> {
        self.record_dir(path.as_ref());
        self.inner.read_dir_async(path).await
    }

    fn rename_sync(&self, oldpath: &CheckedPath, newpath: &CheckedPath) -> FsResult<()> {
        self.inner.rename_sync(oldpath, newpath)
    }

    async fn rename_async(&self, oldpath: CheckedPathBuf, newpath: CheckedPathBuf) -> FsResult<()> {
        self.inner.rename_async(oldpath, newpath).await
    }

    fn rmdir_sync(&self, path: &CheckedPath) -> FsResult<()> {
        self.inner.rmdir_sync(path)
    }

    async fn rmdir_async(&self, path: CheckedPathBuf) -> FsResult<()> {
        self.inner.rmdir_async(path).await
    }

    fn link_sync(&self, oldpath: &CheckedPath, newpath: &CheckedPath) -> FsResult<()> {
        self.inner.link_sync(oldpath, newpath)
    }

    async fn link_async(&self, oldpath: CheckedPathBuf, newpath: CheckedPathBuf) -> FsResult<()> {
        self.inner.link_async(oldpath, newpath).await
    }

    fn symlink_sync(
        &self,
        oldpath: &CheckedPath,
        newpath: &CheckedPath,
        file_type: Option<FsFileType>,
    ) -> FsResult<()> {
        self.inner.symlink_sync(oldpath, newpath, file_type)
    }

    async fn symlink_async(
        &self,
        oldpath: CheckedPathBuf,
        newpath: CheckedPathBuf,
        file_type: Option<FsFileType>,
    ) -> FsResult<()> {
        self.inner.symlink_async(oldpath, newpath, file_type).await
    }

    fn read_link_sync(&self, path: &CheckedPath) -> FsResult<PathBuf> {
        self.record(path.as_ref());
        self.inner.read_link_sync(path)
    }

    async fn read_link_async(&self, path: CheckedPathBuf) -> FsResult<PathBuf> {
        self.record(path.as_ref());
        self.inner.read_link_async(path).await
    }

    fn truncate_sync(&self, path: &CheckedPath, len: u64) -> FsResult<()> {
        self.inner.truncate_sync(path, len)
    }

    async fn truncate_async(&self, path: CheckedPathBuf, len: u64) -> FsResult<()> {
        self.inner.truncate_async(path, len).await
    }

    fn utime_sync(
        &self,
        path: &CheckedPath,
        atime_secs: i64,
        atime_nanos: u32,
        mtime_secs: i64,
        mtime_nanos: u32,
    ) -> FsResult<()> {
        self.inner
            .utime_sync(path, atime_secs, atime_nanos, mtime_secs, mtime_nanos)
    }

    async fn utime_async(
        &self,
        path: CheckedPathBuf,
        atime_secs: i64,
        atime_nanos: u32,
        mtime_secs: i64,
        mtime_nanos: u32,
    ) -> FsResult<()> {
        self.inner
            .utime_async(path, atime_secs, atime_nanos, mtime_secs, mtime_nanos)
            .await
    }

    fn lutime_sync(
        &self,
        path: &CheckedPath,
        atime_secs: i64,
        atime_nanos: u32,
        mtime_secs: i64,
        mtime_nanos: u32,
    ) -> FsResult<()> {
        self.inner
            .lutime_sync(path, atime_secs, atime_nanos, mtime_secs, mtime_nanos)
    }

    async fn lutime_async(
        &self,
        path: CheckedPathBuf,
        atime_secs: i64,
        atime_nanos: u32,
        mtime_secs: i64,
        mtime_nanos: u32,
    ) -> FsResult<()> {
        self.inner
            .lutime_async(path, atime_secs, atime_nanos, mtime_secs, mtime_nanos)
            .await
    }

    fn write_file_sync(
        &self,
        path: &CheckedPath,
        options: OpenOptions,
        data: &[u8],
    ) -> FsResult<()> {
        self.inner.write_file_sync(path, options, data)
    }

    async fn write_file_async<'a>(
        &'a self,
        path: CheckedPathBuf,
        options: OpenOptions,
        data: Box<[u8]>,
    ) -> FsResult<()> {
        self.inner.write_file_async(path, options, data).await
    }

    fn read_file_sync(
        &self,
        path: &CheckedPath,
        options: OpenOptions,
    ) -> FsResult<Cow<'static, [u8]>> {
        self.record(path.as_ref());
        self.inner.read_file_sync(path, options)
    }

    async fn read_file_async<'a>(
        &'a self,
        path: CheckedPathBuf,
        options: OpenOptions,
    ) -> FsResult<Cow<'static, [u8]>> {
        self.record(path.as_ref());
        self.inner.read_file_async(path, options).await
    }

    fn is_file_sync(&self, path: &CheckedPath) -> bool {
        self.record(path.as_ref());
        self.inner.is_file_sync(path)
    }

    fn is_dir_sync(&self, path: &CheckedPath) -> bool {
        self.record(path.as_ref());
        self.inner.is_dir_sync(path)
    }

    fn exists_sync(&self, path: &CheckedPath) -> bool {
        self.record(path.as_ref());
        self.inner.exists_sync(path)
    }

    async fn exists_async(&self, path: CheckedPathBuf) -> FsResult<bool> {
        self.record(path.as_ref());
        self.inner.exists_async(path).await
    }

    fn read_text_file_lossy_sync(&self, path: &CheckedPath) -> FsResult<Cow<'static, str>> {
        self.record(path.as_ref());
        self.inner.read_text_file_lossy_sync(path)
    }

    async fn read_text_file_lossy_async<'a>(
        &'a self,
        path: CheckedPathBuf,
    ) -> FsResult<Cow<'static, str>> {
        self.record(path.as_ref());
        self.inner.read_text_file_lossy_async(path).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_that_is_off_opens_no_window_and_records_nothing() {
        let log = ReadLog::default();
        let id = log.begin();
        log.record(Path::new("/one.txt"));
        assert!(log.finish(id).is_empty(), "off by default: no window");
        assert_eq!(log.open.load(std::sync::atomic::Ordering::Acquire), 0);
        assert!(log.windows.lock().unwrap().is_empty());
        log.set_enabled(true);
        let id = log.begin();
        log.record(Path::new("/two.txt"));
        assert_eq!(log.finish(id).files, vec![PathBuf::from("/two.txt")]);
        assert_eq!(
            log.open.load(std::sync::atomic::Ordering::Acquire),
            0,
            "the counter follows the windows"
        );
    }

    #[test]
    fn reads_are_charged_to_every_open_window_and_only_then() {
        let log = ReadLog::default();
        log.set_enabled(true);
        // No window open: recording is a no-op (the hot steady-state).
        log.record(Path::new("/idle.txt"));
        let a = log.begin();
        log.record(Path::new("/one.txt"));
        let b = log.begin();
        log.record(Path::new("/two.txt"));
        let got_a = log.finish(a).files;
        log.record(Path::new("/three.txt"));
        let got_b = log.finish(b).files;
        assert!(got_a.contains(&PathBuf::from("/one.txt")));
        assert!(
            got_a.contains(&PathBuf::from("/two.txt")),
            "charge-all while open"
        );
        assert!(!got_a.contains(&PathBuf::from("/idle.txt")));
        assert!(
            !got_b.contains(&PathBuf::from("/one.txt")),
            "opened after that read"
        );
        assert!(
            got_b.contains(&PathBuf::from("/three.txt")),
            "window b still open"
        );
        assert!(log.finish(a).is_empty(), "double finish is inert");
    }

    #[test]
    fn tracing_fs_records_reads_and_delegates_content() {
        use deno_runtime::deno_permissions::CheckedPathBuf;
        let dir = std::env::temp_dir().join(format!("oj-tracingfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("input.txt");
        std::fs::write(&file, b"hello").unwrap();

        let log = Arc::new(ReadLog::default());
        log.set_enabled(true);
        let fs = TracingFs::new(log.clone());
        let id = log.begin();
        let checked = CheckedPathBuf::unsafe_new(file.clone());
        let read = fs
            .read_file_sync(&checked.as_checked_path(), OpenOptions::read())
            .unwrap();
        assert_eq!(&*read, b"hello", "delegation is verbatim");
        let seen = log.finish(id).files;
        assert!(
            seen.contains(&file),
            "the read landed in the window: {seen:?}"
        );
        // Writes are not reads: opening for write records nothing.
        let id = log.begin();
        let out = dir.join("out.txt");
        let checked_out = CheckedPathBuf::unsafe_new(out.clone());
        fs.write_file_sync(
            &checked_out.as_checked_path(),
            OpenOptions::write(true, false, true, None),
            b"x",
        )
        .unwrap();
        let seen = log.finish(id);
        assert!(
            !seen.files.contains(&out),
            "write-only open is not a content read"
        );
        assert!(seen.dirs.is_empty());
    }

    /// A temp dir of this test's own, with a file in it.
    fn scratch(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("oj-tracingfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("input.txt");
        std::fs::write(&file, b"hello").unwrap();
        (dir, file)
    }

    #[test]
    fn a_directory_listing_is_a_directory_row_not_a_file_row() {
        use deno_runtime::deno_permissions::CheckedPathBuf;
        let (dir, file) = scratch("readdir");
        let log = Arc::new(ReadLog::default());
        log.set_enabled(true);
        let fs = TracingFs::new(log.clone());
        let id = log.begin();
        let checked = CheckedPathBuf::unsafe_new(dir.clone());
        let entries = fs.read_dir_sync(&checked.as_checked_path()).unwrap();
        assert_eq!(entries.len(), 1, "delegation is verbatim");
        let seen = log.finish(id);
        assert_eq!(seen.dirs, vec![dir.clone()]);
        assert!(
            !seen.files.contains(&dir) && !seen.files.contains(&file),
            "a listing names no file: {seen:?}"
        );
    }

    #[test]
    fn existence_checks_are_file_rows() {
        use deno_runtime::deno_permissions::CheckedPathBuf;
        let (dir, file) = scratch("exists");
        let missing = dir.join("absent.txt");
        let log = Arc::new(ReadLog::default());
        log.set_enabled(true);
        let fs = TracingFs::new(log.clone());
        let id = log.begin();
        let present = CheckedPathBuf::unsafe_new(file.clone());
        let absent = CheckedPathBuf::unsafe_new(missing.clone());
        assert!(fs.exists_sync(&present.as_checked_path()));
        assert!(!fs.exists_sync(&absent.as_checked_path()));
        assert!(fs.stat_sync(&absent.as_checked_path()).is_err());
        let link = dir.join("input.lnk");
        let checked_link = CheckedPathBuf::unsafe_new(link.clone());
        fs.lstat_sync(&checked_link.as_checked_path()).ok();
        fs.realpath_sync(&present.as_checked_path()).unwrap();
        assert!(fs.is_file_sync(&present.as_checked_path()));
        // An open that probes without reading or writing is a check too
        // (RealFs refuses the mode-less open; the probe was still made).
        let probe = CheckedPathBuf::unsafe_new(dir.join("probe.txt"));
        let mut options = OpenOptions::read();
        options.read = false;
        fs.open_sync(&probe.as_checked_path(), options).ok();
        let seen = log.finish(id);
        for p in [&file, &missing, &link, &dir.join("probe.txt")] {
            assert!(seen.files.contains(p), "{p:?} not in {seen:?}");
        }
        assert!(seen.dirs.is_empty(), "a check lists nothing: {seen:?}");
    }

    #[test]
    fn a_relative_path_is_recorded_against_the_process_cwd() {
        let log = ReadLog::default();
        log.set_enabled(true);
        let id = log.begin();
        log.record(Path::new("package.json"));
        log.record_dir(Path::new("src"));
        let seen = log.finish(id);
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(seen.files, vec![cwd.join("package.json")]);
        assert_eq!(seen.dirs, vec![cwd.join("src")]);
    }

    #[test]
    fn checks_and_listings_cost_nothing_with_no_window_open() {
        use deno_runtime::deno_permissions::CheckedPathBuf;
        let (dir, file) = scratch("idle");
        let log = Arc::new(ReadLog::default());
        log.set_enabled(true);
        let fs = TracingFs::new(log.clone());
        let checked_dir = CheckedPathBuf::unsafe_new(dir.clone());
        let checked_file = CheckedPathBuf::unsafe_new(file.clone());
        fs.read_dir_sync(&checked_dir.as_checked_path()).unwrap();
        fs.exists_sync(&checked_file.as_checked_path());
        fs.stat_sync(&checked_file.as_checked_path()).unwrap();
        assert!(log.windows.lock().unwrap().is_empty(), "nothing was kept");
        // The next window starts empty: nothing leaked from the idle period.
        let id = log.begin();
        assert!(log.finish(id).is_empty());
    }
}
