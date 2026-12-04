// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::integrity;

use super::memo::{build_memo, read_memo, verified_digests, write_memo};
use super::{
    hash_file, par_map, read_chunk_index, read_closure, read_css_urls, read_manifest, touch,
    ChunkIndexFile, GenerationManifest, ManifestFile, PinnedBundle, StartBundleStore, ARTIFACTS,
    BLOBS_DIR, CHUNKS_DIR, CLOSURE_FILE, GLOB_SCOPES_FILE, MANIFEST_FILE, START_BUNDLE_FORMAT,
};

impl StartBundleStore {
    pub fn persist(&self, start_dir: &Path) -> Option<(String, PinnedBundle)> {
        self.persist_if(start_dir, || true)
    }

    /// [`persist`](Self::persist) for a bundle whose inputs may have moved
    /// while it was built. The key is the closure's contents as they are
    /// now, which stand for what the bundle was built from only when no file
    /// changed since the bundler read it: `as_built` says so, asked once the
    /// contents are hashed (a later save cannot change the key any more).
    /// Nothing is stored when it says no, since the key would name sources
    /// the bundle does not hold.
    pub fn persist_if(
        &self,
        start_dir: &Path,
        as_built: impl FnOnce() -> bool,
    ) -> Option<(String, PinnedBundle)> {
        // Ordered and deduplicated by id, exactly as a restore reads the
        // stored closure back: a file outside the root (a symlinked package)
        // ids by its canonical path, which sorts apart from its in-root
        // spelling, and two spellings of one file are one id.
        let mut pairs: Vec<(String, PathBuf)> = read_closure(&start_dir.join(CLOSURE_FILE))?
            .into_iter()
            .map(|p| (self.closure_id(&p), p))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs.dedup_by(|a, b| a.0 == b.0);
        let (ids, files): (Vec<String>, Vec<PathBuf>) = pairs.into_iter().unzip();
        // A dev rebundle persists after every edit: files this root's memo
        // still vouches for (same size and mtime, settled past its freshness
        // window) keep their digest unread.
        let memo = read_memo(&self.local);
        let digests = verified_digests(&files, &ids, memo.as_ref());
        let globs =
            self.relocate_globs(&fs::read_to_string(start_dir.join(GLOB_SCOPES_FILE)).ok()?);
        let pin_root = super::globs_pin_root(&globs);
        let key = self
            .key_from(&files, &ids, &digests.hashes, pin_root)
            .ok()?;
        if !as_built() {
            return None;
        }
        let index = read_chunk_index(start_dir)?;
        let css_urls = read_css_urls(start_dir);
        let chunk_dir = start_dir.join(CHUNKS_DIR);
        let blobs = self.dir.join(BLOBS_DIR);
        let manifest_files = store_chunk_blobs(&index.files, &chunk_dir, &blobs)?;
        let manifest = GenerationManifest {
            format: START_BUNDLE_FORMAT,
            salt_id: self.salt_id(),
            entry: index.entry,
            css_urls,
            files: manifest_files,
        };
        let entry = self.dir.join(&key);
        // The same sources bundled again to other chunks: the bundle just
        // built takes the key. The stored one was built from something the
        // key does not cover, and kept, every restore would bring it back.
        // Renamed aside before it is deleted: a restore in another process
        // finds the generation whole or not at all.
        if entry.is_dir() && read_manifest(&entry).as_ref() != Some(&manifest) {
            // Another root serves the stored generation live, from its blobs:
            // replacing it would sweep the chunks from under that server. This
            // build serves from its own dir; the next boot restores the stored
            // one, built from the same sources.
            if self.pinned_by_another_root(&key) {
                self.write_current(&key);
                return PinnedBundle::from_build_dir(start_dir).map(|pinned| (key, pinned));
            }
            let aside = self.dir.join(format!(
                ".tmp-replaced-{}-{}",
                key.get(..16)?,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&aside);
            if fs::rename(&entry, &aside).is_err() {
                let _ = fs::remove_dir_all(&entry);
            }
            let _ = fs::remove_dir_all(&aside);
        }
        if !entry.is_dir() {
            self.commit_generation(start_dir, &key, &manifest, &entry, &ids, &globs)?;
        }
        write_memo(&self.local, &build_memo(&ids, &digests));
        touch(&entry);
        self.write_current(&key);
        // Enforce the window at write time like Vite's dep-cache commit:
        // constant work here, deletion and blob accounting in the background.
        // The full budget prune stays a boot-only pass.
        self.enforce_window(self.keep_generations);
        // Another instance's prune can sweep a blob this persist dedup-skipped,
        // between the existence check and the generation rename (its scan saw
        // no generation referencing it yet). The chunk sources are still in
        // the build dir, so re-copy whatever is missing; a sweep that starts
        // after the rename sees this manifest and keeps its blobs.
        for (name, f) in &manifest.files {
            let blob = blobs.join(&f.hash);
            if blob.is_file() {
                continue;
            }
            if !write_blob(&chunk_dir.join(name), &blobs, &f.hash) && !blob.is_file() {
                return None;
            }
        }
        Some((key, self.pin(&manifest)))
    }

    /// Stages the generation dir under `.tmp-` and renames it into place. A
    /// failed rename is fine when a racing writer committed the same key.
    /// The closure is stored as ids and the globs relocated, so the entry
    /// means the same in every worktree.
    fn commit_generation(
        &self,
        start_dir: &Path,
        key: &str,
        manifest: &GenerationManifest,
        entry: &Path,
        ids: &[String],
        globs: &str,
    ) -> Option<()> {
        // A fresh staging dir under an unpredictable name, created (not
        // reused) so nothing planted at the path is written through, and
        // every file in it created new.
        let tmp = self
            .dir
            .join(format!(".tmp-{}-{}", key.get(..16)?, integrity::temp_tag()));
        fs::create_dir_all(&self.dir).ok()?;
        fs::create_dir(&tmp).ok()?;
        let copy = |name: &str| {
            fs::read(start_dir.join(name))
                .and_then(|bytes| integrity::write_new(&tmp.join(name), &bytes))
                .is_ok()
        };
        let staged = ARTIFACTS
            .into_iter()
            .filter(|name| *name != GLOB_SCOPES_FILE)
            .all(copy)
            && integrity::write_new(&tmp.join(GLOB_SCOPES_FILE), globs.as_bytes()).is_ok()
            && serde_json::to_vec(ids)
                .is_ok_and(|bytes| integrity::write_new(&tmp.join(CLOSURE_FILE), &bytes).is_ok());
        if !staged {
            let _ = fs::remove_dir_all(&tmp);
            return None;
        }
        let bytes = serde_json::to_vec(manifest).ok()?;
        if integrity::write_new(&tmp.join(MANIFEST_FILE), &bytes).is_err() {
            let _ = fs::remove_dir_all(&tmp);
            return None;
        }
        if fs::rename(&tmp, entry).is_err() {
            let _ = fs::remove_dir_all(&tmp);
            if !entry.is_dir() {
                return None;
            }
        }
        Some(())
    }
}

/// Hashes every chunk, copies the ones not yet in the content-addressed blob
/// store, and returns the manifest's name -> (hash, size) map.
fn store_chunk_blobs(
    chunks: &[ChunkIndexFile],
    chunk_dir: &Path,
    blobs: &Path,
) -> Option<BTreeMap<String, ManifestFile>> {
    let chunk_paths: Vec<PathBuf> = chunks.iter().map(|f| chunk_dir.join(&f.name)).collect();
    let chunk_hashes = par_map(&chunk_paths, |p| hash_file(p));
    fs::create_dir_all(blobs).ok()?;
    let mut manifest_files = BTreeMap::new();
    for (f, (path, hash)) in chunks.iter().zip(chunk_paths.iter().zip(&chunk_hashes)) {
        let hex = hash.as_ref()?.to_hex().to_string();
        let size = fs::metadata(path).ok()?.len();
        if !blobs.join(&hex).is_file() && !write_blob(path, blobs, &hex) {
            return None;
        }
        manifest_files.insert(f.name.clone(), ManifestFile { hash: hex, size });
    }
    Some(manifest_files)
}

/// Copies `src` to `blobs/<hash>` via a `.tmp-` file and rename. A failed
/// rename still succeeds when a racing writer already committed the blob.
/// The temp file is created new under an unpredictable name, never opened
/// through a path something else put there first.
fn write_blob(src: &Path, blobs: &Path, hash: &str) -> bool {
    let blob = blobs.join(hash);
    let tmp = blobs.join(format!(
        ".tmp-{}-{}",
        hash.get(..16).unwrap_or(hash),
        integrity::temp_tag()
    ));
    let copied = fs::File::open(src).and_then(|mut from| {
        let mut to = integrity::open_new(&tmp)?;
        std::io::copy(&mut from, &mut to).map(|_| ())
    });
    if copied.is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, &blob).is_err() {
        let _ = fs::remove_file(&tmp);
        return blob.is_file();
    }
    true
}
