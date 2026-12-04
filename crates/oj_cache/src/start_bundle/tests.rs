// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use super::*;
use std::time::Duration;

struct Fixture {
    root: PathBuf,
    start: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "oj-start-bundle-test-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let start = crate::cache_root(&root).join("start");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&start).unwrap();
        fs::write(root.join("package.json"), b"{}").unwrap();
        let fx = Self { root, start };
        fx.write_module("a.tsx", "export const a = 1;");
        fx.write_module("b.tsx", "export const b = 2;");
        fx.write_build("bundle-v1");
        fx
    }

    /// The single-directory layout, pinned to fixture-local paths so no
    /// test reaches the developer's real shared store.
    fn store_with(&self, verify: VerifyMode, mode: &str) -> StartBundleStore {
        let local = crate::cache_root(&self.root).join("start-bundle");
        StartBundleStore::at_dirs(
            &self.root,
            local.clone(),
            local,
            KEEP_GENERATIONS,
            "0.0.1-test",
            verify,
            mode,
        )
    }

    fn store(&self) -> StartBundleStore {
        self.store_with(VerifyMode::Standard, "development")
    }

    fn full_store(&self) -> StartBundleStore {
        self.store_with(VerifyMode::Full, "development")
    }

    fn memo_path(&self) -> PathBuf {
        crate::cache_root(&self.root)
            .join("start-bundle")
            .join(MEMO_FILE)
    }

    fn module(&self, name: &str) -> PathBuf {
        self.root.join("src").join(name)
    }

    fn write_module(&self, name: &str, code: &str) {
        fs::write(self.module(name), code).unwrap();
    }

    /// Backdate module mtimes past the memo freshness window so persist
    /// records them (freshly written files are deliberately left out).
    fn settle_modules(&self) {
        let old = SystemTime::now() - Duration::from_secs(3600);
        for name in ["a.tsx", "b.tsx"] {
            set_mtime(&self.module(name), old);
        }
    }

    /// Simulate what the client bundle leaves in .oj-cache/start:
    /// the chunk dir, its index, and the small artifacts. The
    /// `shared.js` chunk keeps the same bytes across builds so blob
    /// dedupe is observable; the entry chunk carries the marker.
    fn write_build(&self, marker: &str) {
        let closure = vec![
            self.module("a.tsx").display().to_string(),
            self.module("b.tsx").display().to_string(),
        ];
        fs::write(
            self.start.join(CLOSURE_FILE),
            serde_json::to_vec(&closure).unwrap(),
        )
        .unwrap();
        let chunks = self.start.join(CHUNKS_DIR);
        let _ = fs::remove_dir_all(&chunks);
        fs::create_dir_all(&chunks).unwrap();
        fs::write(chunks.join("client-entry.js"), marker).unwrap();
        fs::write(chunks.join("shared-x.js"), "shared bytes").unwrap();
        let index = serde_json::json!({
            "entry": "client-entry.js",
            "files": [
                { "name": "client-entry.js", "size": marker.len() },
                { "name": "shared-x.js", "size": "shared bytes".len() },
            ],
        });
        fs::write(self.start.join(CHUNK_INDEX_FILE), index.to_string()).unwrap();
        fs::write(
            self.start.join(CSS_URLS_FILE),
            br#"["/@oj-start/fs/a.css"]"#,
        )
        .unwrap();
        fs::write(self.start.join("client-entry.modules"), "2").unwrap();
        fs::write(self.start.join("manifest.ts"), format!("// {marker}")).unwrap();
        fs::write(self.start.join(GLOB_SCOPES_FILE), "[]").unwrap();
        fs::write(
            self.start.join("client-modules.json"),
            r#"{"/app/src/a.tsx":"shared-x.js"}"#,
        )
        .unwrap();
    }

    fn clear_start_dir(&self) {
        for name in ARTIFACTS.into_iter().chain([CSS_URLS_FILE]) {
            let _ = fs::remove_file(self.start.join(name));
        }
        let _ = fs::remove_dir_all(self.start.join(CHUNKS_DIR));
    }

    fn entry_dir(&self, key: &str) -> PathBuf {
        crate::cache_root(&self.root).join("start-bundle").join(key)
    }

    fn blob_dir(&self) -> PathBuf {
        crate::cache_root(&self.root)
            .join("start-bundle")
            .join(BLOBS_DIR)
    }

    fn blob_count(&self) -> usize {
        fs::read_dir(self.blob_dir())
            .map(|d| d.flatten().count())
            .unwrap_or(0)
    }

    fn entry_bytes(&self, pinned: &PinnedBundle) -> String {
        let chunk = pinned.chunk("client-entry.js").unwrap();
        String::from_utf8(fs::read(&chunk.path).unwrap()).unwrap()
    }
}

fn set_mtime(path: &Path, t: SystemTime) {
    let f = fs::OpenOptions::new().append(true).open(path).unwrap();
    f.set_times(fs::FileTimes::new().set_modified(t)).unwrap();
}

fn no_globs(_: &str) -> Vec<PathBuf> {
    Vec::new()
}

// Vite expands every import.meta.glob anew on each start: a file a stored
// generation's glob expands to today but its bundle never read (added while
// no server watched) misses, and the glob's members it did read restore.
#[test]
fn a_file_new_to_a_bundled_glob_misses_the_restore() {
    let fx = Fixture::new("globgrew");
    fs::write(
        fx.start.join(GLOB_SCOPES_FILE),
        r#"[{"patterns":["src/*.tsx"]}]"#,
    )
    .unwrap();
    fx.store().persist(&fx.start).unwrap();
    fx.clear_start_dir();
    let src = fx.root.join("src");
    let members = |scopes: &str| {
        assert!(scopes.contains("src/*.tsx"));
        let mut files: Vec<PathBuf> = fs::read_dir(&src)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        files
    };
    assert!(fx.store().restore(&fx.start, members).is_ok());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &fs::read_to_string(fx.start.join(GLOB_SCOPES_FILE)).unwrap()
        )
        .unwrap(),
        serde_json::json!([{"patterns":["src/*.tsx"]}]),
        "the restore brings the calls back for the dev gate"
    );
    fx.write_module("c.tsx", "export const c = 3;");
    assert_eq!(
        fx.store().restore(&fx.start, members).map(|_| ()),
        Err(Miss::GlobGrew(fx.module("c.tsx")))
    );
}

#[test]
fn restore_misses_without_previous_build() {
    let fx = Fixture::new("nolatest");
    assert!(matches!(
        fx.store().restore(&fx.start, no_globs),
        Err(Miss::NoPreviousBuild)
    ));
}

#[test]
fn persist_then_restore_roundtrips_artifacts() {
    let fx = Fixture::new("roundtrip");
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fx.clear_start_dir();
    let (stats, pinned) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(stats.files, 2);
    assert_eq!(stats.chunks, 2);
    assert_eq!(fx.entry_bytes(&pinned), "bundle-v1");
    assert_eq!(
        fs::read_to_string(&pinned.chunk("shared-x.js").unwrap().path).unwrap(),
        "shared bytes"
    );
    assert_eq!(
        fs::read_to_string(fx.start.join("manifest.ts")).unwrap(),
        "// bundle-v1"
    );
    // The chunk each module is in comes back with the bundle.
    assert_eq!(
        fs::read_to_string(fx.start.join("client-modules.json")).unwrap(),
        r#"{"/app/src/a.tsx":"shared-x.js"}"#
    );
    assert_eq!(
        fs::read_to_string(fx.start.join(CSS_URLS_FILE)).unwrap(),
        r#"["/@oj-start/fs/a.css"]"#
    );
    assert!(
        !fx.start.join(CHUNKS_DIR).exists(),
        "restore must not copy chunk bytes back into the start dir"
    );
}

// A restore reports each closure file under the stat its key was verified
// at, with the digest of its bytes, and vouches by the stat only for a file
// outside the slack.
#[test]
fn a_restore_vouches_only_for_settled_files() {
    let fx = Fixture::new("restoreinputs");
    fx.store().persist(&fx.start).unwrap();
    fx.clear_start_dir();
    // Modified "a minute from now": inside the slack however long the
    // machine takes to get from here to the restore.
    let soon = SystemTime::now() + Duration::from_secs(60);
    for name in ["a.tsx", "b.tsx"] {
        set_mtime(&fx.module(name), soon);
    }
    let reported = |settled: bool| {
        let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
        assert_eq!(stats.inputs.len(), 2);
        for input in &stats.inputs {
            let meta = fs::metadata(&input.file).unwrap();
            assert_eq!(input.stat, Some((meta.len(), mtime_ns(&meta).unwrap())));
            assert_eq!(
                input.digest,
                *blake3::hash(&fs::read(&input.file).unwrap()).as_bytes()
            );
            assert_eq!(input.settled, settled, "{:?}", input.file);
        }
    };
    reported(false);
    fx.settle_modules();
    reported(true);
}

// A file the restore hashed but could not stat usefully (an mtime before the
// epoch here) is still one of the bundle's inputs, with its digest and no
// stat to vouch for it.
#[test]
fn a_restore_keeps_an_input_it_has_no_stat_for() {
    let fx = Fixture::new("restorenostat");
    fx.settle_modules();
    fx.store().persist(&fx.start).unwrap();
    fx.clear_start_dir();
    set_mtime(
        &fx.module("b.tsx"),
        UNIX_EPOCH - Duration::from_secs(86_400),
    );
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    let digest = |name: &str| *blake3::hash(&fs::read(fx.module(name)).unwrap()).as_bytes();
    let a = fs::metadata(fx.module("a.tsx")).unwrap();
    assert_eq!(
        stats.inputs,
        vec![
            RestoredInput {
                file: fx.module("a.tsx"),
                stat: Some((a.len(), mtime_ns(&a).unwrap())),
                digest: digest("a.tsx"),
                settled: true,
            },
            RestoredInput {
                file: fx.module("b.tsx"),
                stat: None,
                digest: digest("b.tsx"),
                settled: false,
            },
        ]
    );
}

// The dev server's rebundle gate reads closure.json: a restore brings back
// the restored generation's list, over one a later build left that may lack
// some of the restored bundle's files.
#[test]
fn a_restore_brings_back_its_closure_list() {
    let fx = Fixture::new("restoreclosure");
    let persisted = fs::read_to_string(fx.start.join(CLOSURE_FILE)).unwrap();
    fx.store().persist(&fx.start).unwrap();
    fx.clear_start_dir();
    let later = serde_json::to_vec(&[fx.module("a.tsx")]).unwrap();
    fs::write(fx.start.join(CLOSURE_FILE), later).unwrap();
    fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(
        fs::read_to_string(fx.start.join(CLOSURE_FILE)).unwrap(),
        persisted
    );
}

#[test]
fn names_absent_from_the_manifest_do_not_resolve() {
    let fx = Fixture::new("absent");
    let (_, pinned) = fx.store().persist(&fx.start).unwrap();
    assert!(pinned.chunk("client-entry.js").is_some());
    assert!(pinned.chunk("shared-x.js").is_some());
    assert!(pinned.chunk("other-chunk.js").is_none());
    assert!(pinned.chunk("../../../etc/passwd").is_none());
}

#[test]
fn pinned_bundle_comes_from_the_blob_store_not_the_build_dir() {
    let fx = Fixture::new("blobpaths");
    let (_, pinned) = fx.store().persist(&fx.start).unwrap();
    let chunk = pinned.chunk("client-entry.js").unwrap();
    assert!(chunk.path.starts_with(fx.blob_dir()), "{:?}", chunk.path);
    assert_eq!(
        chunk.hash.as_deref(),
        Some(blake3::hash(b"bundle-v1").to_hex().as_str())
    );
}

#[test]
fn from_build_dir_pins_the_fresh_build() {
    let fx = Fixture::new("builddir");
    let pinned = PinnedBundle::from_build_dir(&fx.start).unwrap();
    assert_eq!(pinned.entry, "client-entry.js");
    assert_eq!(pinned.len(), 2);
    let chunk = pinned.chunk("shared-x.js").unwrap();
    assert!(chunk.path.starts_with(fx.start.join(CHUNKS_DIR)));
    assert_eq!(chunk.hash, None);
    assert!(pinned.chunk("missing.js").is_none());
}

#[test]
fn source_edit_changes_key_and_misses_until_repersisted() {
    let fx = Fixture::new("edit");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fx.write_module("a.tsx", "export const a = 99;");
    match fx.store().restore(&fx.start, no_globs) {
        Err(Miss::NoEntryForKey(k)) => assert_ne!(k, key),
        other => panic!("expected key miss, got {other:?}"),
    }
    fx.write_build("bundle-v2");
    let (key2, _) = fx.store().persist(&fx.start).unwrap();
    assert_ne!(key2, key);
    fx.clear_start_dir();
    assert_eq!(fx.store().restore(&fx.start, no_globs).unwrap().0.key, key2);
}

// The key is the closure's contents at the persist, and a file saved while
// its bundle was building is hashed as saved: the bundle of the old code
// would be stored under the new code's key, the one every later restore
// computes. Such a bundle is not stored.
#[test]
fn a_bundle_whose_sources_moved_while_it_built_is_not_stored() {
    let fx = Fixture::new("moved-while-built");
    let (first, _) = fx.store().persist(&fx.start).unwrap();
    // bundle-v2 read the first a.tsx; this save lands before the persist.
    fx.write_build("bundle-v2");
    fx.write_module("a.tsx", "export const a = 'saved while bundling';");
    assert!(fx.store().persist_if(&fx.start, || false).is_none());
    fx.clear_start_dir();
    match fx.store().restore(&fx.start, no_globs) {
        Err(Miss::NoEntryForKey(key)) => assert_ne!(key, first),
        other => panic!("the saved source restored a bundle: {other:?}"),
    }

    // The save's own rebundle is the bundle of those contents.
    fx.write_build("bundle-v3");
    let (key, _) = fx.store().persist_if(&fx.start, || true).unwrap();
    fx.clear_start_dir();
    let (stats, pinned) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(fx.entry_bytes(&pinned), "bundle-v3");
}

// A generation already stored under the key of a newer bundle was built from
// something the key does not cover: the newer bundle replaces it, or the old
// chunks would restore on every boot until the cache directory was deleted.
#[test]
fn a_rebuild_of_the_same_sources_replaces_the_stored_bundle() {
    let fx = Fixture::new("same-key-rebuild");
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fx.write_build("bundle-v2");
    let (again, pinned) = fx.store().persist(&fx.start).unwrap();
    assert_eq!(again, key);
    assert_eq!(fx.entry_bytes(&pinned), "bundle-v2");
    fx.clear_start_dir();
    let (stats, pinned) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(fx.entry_bytes(&pinned), "bundle-v2");
    assert_eq!(
        fs::read_to_string(fx.start.join("manifest.ts")).unwrap(),
        "// bundle-v2"
    );
}

#[test]
fn reverting_an_edit_pins_the_older_generation() {
    let fx = Fixture::new("revert");
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fx.write_module("a.tsx", "export const a = 99;");
    fx.write_build("bundle-v2");
    fx.store().persist(&fx.start).unwrap();
    fx.write_module("a.tsx", "export const a = 1;");
    // current points at v2, whose closure lists the same files; the
    // recomputed key lands back on the v1 generation, and the pointer
    // swings back to it.
    let (stats, pinned) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(fx.entry_bytes(&pinned), "bundle-v1");
    let current = fs::read_to_string(
        crate::cache_root(&fx.root)
            .join("start-bundle")
            .join(CURRENT_FILE),
    )
    .unwrap();
    assert_eq!(
        current.trim(),
        key,
        "pointer swaps to the pinned generation"
    );
}

#[test]
fn generations_share_identical_chunks_in_the_blob_store() {
    let fx = Fixture::new("dedupe");
    fx.store().persist(&fx.start).unwrap();
    assert_eq!(fx.blob_count(), 2, "entry + shared chunk");
    fx.write_module("a.tsx", "export const a = 99;");
    fx.write_build("bundle-v2");
    fx.store().persist(&fx.start).unwrap();
    // Second generation adds a new entry blob; shared-x.js dedupes.
    assert_eq!(fx.blob_count(), 3, "shared chunk stored once");
}

#[test]
fn deleted_closure_file_is_a_miss_not_a_panic() {
    let fx = Fixture::new("deleted");
    fx.store().persist(&fx.start).unwrap();
    fs::remove_file(fx.module("b.tsx")).unwrap();
    assert!(matches!(
        fx.store().restore(&fx.start, no_globs),
        Err(Miss::ClosureFileUnreadable(_))
    ));
}

#[test]
fn epoch_input_changes_the_key() {
    let fx = Fixture::new("epoch");
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fs::write(fx.root.join("package.json"), b"{\"name\":\"x\"}").unwrap();
    match fx.store().restore(&fx.start, no_globs) {
        Err(Miss::NoEntryForKey(k)) => assert_ne!(k, key),
        other => panic!("expected key miss, got {other:?}"),
    }
    let local = crate::cache_root(&fx.root).join("start-bundle");
    let other_version = StartBundleStore::at_dirs(
        &fx.root,
        local.clone(),
        local,
        KEEP_GENERATIONS,
        "9.9.9",
        VerifyMode::Standard,
        "development",
    )
    .persist(&fx.start);
    assert_ne!(other_version.unwrap().0, key, "tool version salts the key");
}

// An input no closure lists (the client bundle's route trees) keys the
// generation by its contents: another content misses the restore, the same
// content restores it, and a missing file is a key of its own.
#[test]
fn files_outside_the_closure_key_the_generation_by_content() {
    let fx = Fixture::new("keyed-files");
    let tree = fx.root.join("route-tree.client.js");
    fs::write(&tree, "routes: [/]").unwrap();
    let keyed = || fx.store().keyed_by_files(std::slice::from_ref(&tree));
    let (key, _) = keyed().persist(&fx.start).unwrap();
    assert!(keyed().restore(&fx.start, no_globs).is_ok());
    fs::write(&tree, "routes: [/, /extra]").unwrap();
    match keyed().restore(&fx.start, no_globs) {
        Err(Miss::NoEntryForKey(k)) => assert_ne!(k, key),
        other => panic!("expected key miss, got {other:?}"),
    }
    fs::write(&tree, "routes: [/]").unwrap();
    assert_eq!(keyed().restore(&fx.start, no_globs).unwrap().0.key, key);
    fs::remove_file(&tree).unwrap();
    assert!(matches!(
        keyed().restore(&fx.start, no_globs),
        Err(Miss::NoEntryForKey(_))
    ));
    assert_ne!(
        fx.store().persist(&fx.start).unwrap().0,
        key,
        "an unkeyed store names another generation"
    );
}

#[test]
fn dev_mode_and_its_env_file_change_the_key() {
    let fx = Fixture::new("mode");
    let staging = |_: &Path| fx.store_with(VerifyMode::Standard, "staging");
    let (dev_key, _) = fx.store().persist(&fx.start).unwrap();
    let (staging_key, _) = staging(&fx.root).persist(&fx.start).unwrap();
    assert_ne!(staging_key, dev_key, "the mode salts the key");
    fs::write(fx.root.join(".env.staging"), b"VITE_FLAVOR=staging\n").unwrap();
    match staging(&fx.root).restore(&fx.start, no_globs) {
        Err(Miss::NoEntryForKey(k)) => assert_ne!(k, staging_key, ".env.<mode> is a key input"),
        other => panic!("expected key miss, got {other:?}"),
    }
    fs::write(fx.root.join(".env.development"), b"VITE_FLAVOR=dev\n").unwrap();
    match fx.store().restore(&fx.start, no_globs) {
        Err(Miss::NoEntryForKey(k)) => assert_ne!(k, dev_key),
        other => panic!("expected key miss, got {other:?}"),
    }
}

#[test]
fn missing_blob_fails_verification_and_removes_the_entry() {
    let fx = Fixture::new("missing-blob");
    let (key, pinned) = fx.store().persist(&fx.start).unwrap();
    fs::remove_file(&pinned.chunk("shared-x.js").unwrap().path).unwrap();
    match fx.store().restore(&fx.start, no_globs) {
        Err(Miss::ChunkCorrupt { key: k, name, .. }) => {
            assert_eq!(k, key);
            assert_eq!(name, "shared-x.js");
        }
        other => panic!("expected chunk corruption, got {other:?}"),
    }
    assert!(
        !fx.entry_dir(&key).exists(),
        "corrupt entry must be removed"
    );
}

#[test]
fn wrong_size_blob_is_caught_in_standard_mode() {
    let fx = Fixture::new("truncated-blob");
    let (key, pinned) = fx.store().persist(&fx.start).unwrap();
    let blob = &pinned.chunk("client-entry.js").unwrap().path;
    fs::write(blob, b"bundle").unwrap();
    assert!(matches!(
        fx.store().restore(&fx.start, no_globs),
        Err(Miss::ChunkCorrupt { .. })
    ));
    assert!(!fx.entry_dir(&key).exists());
    assert!(!blob.exists(), "corrupt blob must be removed");
}

#[test]
fn same_size_bitflip_is_caught_only_in_full_mode() {
    let fx = Fixture::new("bitflip");
    let (key, pinned) = fx.store().persist(&fx.start).unwrap();
    let blob = pinned.chunk("client-entry.js").unwrap().path.clone();
    fs::write(&blob, b"bundle-vX").unwrap();
    // Standard mode trusts existence + size: the flip passes restore.
    assert!(fx.store().restore(&fx.start, no_globs).is_ok());
    // Full mode re-hashes, detects, removes blob + entry, and misses.
    match fx.full_store().restore(&fx.start, no_globs) {
        Err(Miss::ChunkCorrupt { name, detail, .. }) => {
            assert_eq!(name, "client-entry.js");
            assert!(detail.contains("hash mismatch"), "{detail}");
        }
        other => panic!("expected hash mismatch, got {other:?}"),
    }
    assert!(!fx.entry_dir(&key).exists());
    assert!(!blob.exists());
    // The rebuild path (persist) heals the store.
    fx.write_build("bundle-v1");
    let (key2, pinned2) = fx.full_store().persist(&fx.start).unwrap();
    assert_eq!(key2, key);
    assert_eq!(fx.entry_bytes(&pinned2), "bundle-v1");
    assert!(fx.full_store().restore(&fx.start, no_globs).is_ok());
}

#[test]
fn foreign_format_manifest_is_invalid_by_version() {
    let fx = Fixture::new("format");
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    let manifest_path = fx.entry_dir(&key).join(MANIFEST_FILE);
    let mut v: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    v["format"] = serde_json::json!(START_BUNDLE_FORMAT - 1);
    fs::write(&manifest_path, v.to_string()).unwrap();
    assert!(matches!(
        fx.store().restore(&fx.start, no_globs),
        Err(Miss::EntryCorrupt(_))
    ));
    assert!(!fx.entry_dir(&key).exists());
}

#[test]
fn legacy_entry_without_manifest_is_a_miss() {
    let fx = Fixture::new("legacy");
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fs::remove_file(fx.entry_dir(&key).join(MANIFEST_FILE)).unwrap();
    assert!(matches!(
        fx.store().restore(&fx.start, no_globs),
        Err(Miss::EntryCorrupt(_))
    ));
    assert!(!fx.entry_dir(&key).exists(), "legacy entry removed");
}

#[test]
fn prune_evicts_lru_generations_and_sweeps_unreferenced_blobs() {
    let fx = Fixture::new("prune");
    let store = fx.store();
    let (key1, _) = store.persist(&fx.start).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fx.write_module("a.tsx", "export const a = 2;");
    fx.write_build("bundle-v2");
    let (key2, _) = store.persist(&fx.start).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fx.write_module("a.tsx", "export const a = 3;");
    fx.write_build("bundle-v3");
    let (key3, _) = store.persist(&fx.start).unwrap();
    assert_eq!(fx.blob_count(), 4, "3 entry blobs + 1 shared blob");

    let dir = crate::cache_root(&fx.root).join("start-bundle");
    store.prune(u64::MAX);
    assert!(dir.join(&key1).is_dir(), "under budget: nothing evicted");
    assert_eq!(fx.blob_count(), 4, "all blobs still referenced");
    store.prune(0);
    assert!(!dir.join(&key1).is_dir(), "oldest generation evicted first");
    assert!(!dir.join(&key2).is_dir());
    assert!(
        dir.join(&key3).is_dir(),
        "current generation survives zero budget"
    );
    assert_eq!(
        fx.blob_count(),
        2,
        "evicted generations' unshared blobs swept; shared blob kept"
    );
    assert!(
        fx.store().restore(&fx.start, no_globs).is_ok(),
        "survivor still restores"
    );
}

#[test]
fn persist_enforces_the_generation_window() {
    // Vite keeps ONE dep-cache generation (commit replaces the old dir);
    // the store keeps a small recency window, enforced per persist, so a
    // long editing session cannot accumulate one generation per save.
    let fx = Fixture::new("window");
    let store = fx.store();
    let mut keys = Vec::new();
    for i in 0..(KEEP_GENERATIONS + 4) {
        fx.write_module("a.tsx", &format!("export const a = {i};"));
        fx.write_build(&format!("bundle-w{i}"));
        let (key, _) = store.persist(&fx.start).unwrap();
        keys.push(key);
        std::thread::sleep(Duration::from_millis(20));
    }
    let dir = crate::cache_root(&fx.root).join("start-bundle");
    let count_gens = || {
        std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.path().is_dir()
                    && e.file_name() != "blobs"
                    && e.file_name() != "pins"
                    && !e.file_name().to_string_lossy().starts_with(".tmp-")
            })
            .count()
    };
    // The eviction pass is detached and each thread joins its
    // predecessor, so joining the newest joins them all: the assertions
    // below see the settled store, no polling.
    store.join_eviction();
    let swept = || {
        !std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
    };
    let generations = count_gens();
    assert!(
        generations <= KEEP_GENERATIONS,
        "a save session must not keep a generation per save, kept {generations}"
    );
    assert!(swept(), "the background sweeper removes the renamed dirs");
    assert!(
        dir.join(keys.last().unwrap()).is_dir(),
        "the just-persisted generation survives its own prune"
    );
    assert!(
        !dir.join(&keys[0]).is_dir(),
        "the oldest generation was evicted at write time"
    );
    assert!(
        fx.store().restore(&fx.start, no_globs).is_ok(),
        "current still restores after the window prune"
    );
}

#[cfg(unix)]
#[test]
fn memo_verifies_settled_files_without_reading_them() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("memo-noread");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    for name in ["a.tsx", "b.tsx"] {
        fs::set_permissions(fx.module(name), fs::Permissions::from_mode(0o000)).unwrap();
    }
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(stats.rehashed, 0, "memo hit must not read file contents");
    for name in ["a.tsx", "b.tsx"] {
        fs::set_permissions(fx.module(name), fs::Permissions::from_mode(0o644)).unwrap();
    }
}

// A dev rebundle persists after every edit: settled inputs the current
// generation's memo vouches for keep their digests without being read.
#[cfg(unix)]
#[test]
fn a_repeat_persist_takes_settled_digests_from_the_memo() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("persist-memo");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    for name in ["a.tsx", "b.tsx"] {
        fs::set_permissions(fx.module(name), fs::Permissions::from_mode(0o000)).unwrap();
    }
    fx.write_build("bundle-v2");
    let persisted = fx.store().persist(&fx.start);
    for name in ["a.tsx", "b.tsx"] {
        fs::set_permissions(fx.module(name), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let (again, _) = persisted.expect("the memo vouches for the unreadable inputs");
    assert_eq!(again, key);
}

#[test]
fn a_persist_after_an_edit_rehashes_the_edited_file() {
    let fx = Fixture::new("persist-edit");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fx.write_module("a.tsx", "export const a = 2;");
    fx.write_build("bundle-v2");
    let (edited, _) = fx.store().persist(&fx.start).unwrap();
    assert_ne!(edited, key);
}

#[test]
fn a_persist_still_sees_a_stat_identical_edit_to_a_fresh_file() {
    let fx = Fixture::new("persist-racy");
    // Written moments ago: inside the freshness window, so left out of the
    // memo, and the next persist hashes them again.
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    let mtime = fs::metadata(fx.module("a.tsx"))
        .unwrap()
        .modified()
        .unwrap();
    fx.write_module("a.tsx", "export const a = 9;");
    set_mtime(&fx.module("a.tsx"), mtime);
    let (edited, _) = fx.store().persist(&fx.start).unwrap();
    assert_ne!(edited, key);
}

// A persist hashes its inputs, then copies blobs for as long as that takes:
// an edit landing in between, already past the freshness window by the time
// the memo is written, must not enter it as settled under the old digest.
#[test]
fn an_edit_after_the_hash_is_rehashed_next_time() {
    let fx = Fixture::new("memo-edit-after-hash");
    fx.settle_modules();
    let files = vec![fx.module("a.tsx")];
    let ids = vec!["ws:src/a.tsx".to_string()];
    let digests = memo::verified_digests(&files, &ids, None);
    fx.write_module("a.tsx", "export const a = 7;");
    set_mtime(
        &fx.module("a.tsx"),
        SystemTime::now() - Duration::from_secs(60),
    );
    let memo = memo::build_memo(&ids, &digests);
    let again = memo::verified_digests(&files, &ids, Some(&memo));
    assert_eq!(
        again.rehashed, 1,
        "the memo vouched for the pre-edit digest"
    );
    assert_eq!(again.hashes[0], hash_file(&files[0]));
}

#[test]
fn touched_but_unchanged_file_rehashes_to_the_same_key() {
    let fx = Fixture::new("memo-touch");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fx.write_module("a.tsx", "export const a = 1;");
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key, "same content must reach the same key");
    assert!(stats.rehashed >= 1, "stat mismatch must force a re-hash");
}

#[test]
fn racy_fresh_files_are_not_memoized() {
    let fx = Fixture::new("memo-racy");
    // Modules were written moments ago: inside the freshness window, so
    // persist must leave them out of the memo.
    fx.store().persist(&fx.start).unwrap();
    let orig_mtime = fs::metadata(fx.module("a.tsx"))
        .unwrap()
        .modified()
        .unwrap();
    // Same length, same mtime, different content: only a re-hash can see it.
    fx.write_module("a.tsx", "export const a = 9;");
    set_mtime(&fx.module("a.tsx"), orig_mtime);
    assert!(
        matches!(
            fx.store().restore(&fx.start, no_globs),
            Err(Miss::NoEntryForKey(_))
        ),
        "stat-identical edit within the racy window must still miss"
    );
}

#[test]
fn missing_memo_falls_back_to_full_hash_and_heals() {
    let fx = Fixture::new("memo-fallback");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    let memo_path = fx.memo_path();
    fs::remove_file(&memo_path).unwrap();
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(stats.rehashed, 2, "no memo: every file is hashed");
    assert!(memo_path.is_file(), "successful restore rewrites the memo");
    let (again, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(again.rehashed, 0, "healed memo verifies by stat alone");
}

#[test]
fn corrupt_memo_is_dropped_and_falls_back() {
    let fx = Fixture::new("memo-corrupt");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    let memo_path = fx.memo_path();
    fs::write(&memo_path, b"{ not json").unwrap();
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(stats.rehashed, 2);
}

#[test]
fn identical_worktrees_compute_one_bundle_key() {
    let a = Fixture::new("xwt-key-a");
    let b = Fixture::new("xwt-key-b");
    let (key_a, _) = a.store().persist(&a.start).unwrap();
    let (key_b, _) = b.store().persist(&b.start).unwrap();
    assert_eq!(key_a, key_b, "same content in two roots keys identically");
}

#[test]
fn an_edit_still_changes_the_key_across_worktrees() {
    let a = Fixture::new("xwt-edit-a");
    let b = Fixture::new("xwt-edit-b");
    b.write_module("a.tsx", "export const a = 999;");
    let (key_a, _) = a.store().persist(&a.start).unwrap();
    let (key_b, _) = b.store().persist(&b.start).unwrap();
    assert_ne!(key_a, key_b);
}

#[test]
fn the_stored_closure_is_root_relative() {
    let fx = Fixture::new("rel-closure");
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    let stored: Vec<String> =
        serde_json::from_slice(&fs::read(fx.entry_dir(&key).join(CLOSURE_FILE)).unwrap()).unwrap();
    assert!(!stored.is_empty());
    for entry in &stored {
        assert!(entry.starts_with("ws:"), "stored relative, got {entry}");
        assert!(
            !entry.contains("oj-start-bundle-test"),
            "no root leak: {entry}"
        );
    }
}

#[test]
fn memo_survives_path_spelling_differences() {
    // macOS temp_dir is /var/..., canonical is /private/var/...: the memo is
    // keyed by closure id, so either spelling hits it.
    let fx = Fixture::new("memo-spelling");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(stats.rehashed, 0);
}

/// Generations and blobs in `shared`, pointers under each app.
fn split_store_at(root: &Path, shared: &Path, keep: usize) -> StartBundleStore {
    StartBundleStore::at_dirs(
        root,
        shared.join("start-bundle"),
        crate::cache_root(root).join("start-bundle"),
        keep,
        "0.0.1-test",
        VerifyMode::Standard,
        "development",
    )
}

fn shared_base(label: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "oj-start-bundle-shared-{}-{label}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    base
}

#[test]
fn cold_worktree_restores_through_the_probe() {
    let shared = shared_base("probe");
    let a = Fixture::new("split-probe-a");
    let b = Fixture::new("split-probe-b");
    let (key_a, _) = split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS)
        .persist(&a.start)
        .unwrap();

    // B is cold: no current, no memo, empty start dir.
    b.clear_start_dir();
    let (stats, pinned) = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS)
        .restore(&b.start, no_globs)
        .unwrap();
    assert_eq!(
        stats.key, key_a,
        "the probe predicted A's closure and B's files agreed"
    );
    assert!(!pinned.is_empty());
    assert!(b.start.join("manifest.ts").is_file());
    let local = crate::cache_root(&b.root).join("start-bundle");
    assert!(local.join(CURRENT_FILE).is_file(), "current is per-root");
    assert!(local.join(MEMO_FILE).is_file(), "memo is per-root");
    let pins = fs::read_dir(shared.join("start-bundle").join(PINS_DIR))
        .unwrap()
        .count();
    assert_eq!(pins, 2, "one pin per root");
}

#[test]
fn an_edited_cold_worktree_misses_instead_of_taking_the_wrong_bundle() {
    let shared = shared_base("probe-miss");
    let a = Fixture::new("split-miss-a");
    let b = Fixture::new("split-miss-b");
    split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS)
        .persist(&a.start)
        .unwrap();
    b.write_module("a.tsx", "export const a = 999;");
    let err = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS)
        .restore(&b.start, no_globs)
        .unwrap_err();
    assert!(matches!(err, Miss::NoEntryForKey(_)), "{err:?}");
}

#[test]
fn another_roots_pin_survives_eviction() {
    let shared = shared_base("pin-protect");
    let a = Fixture::new("split-pin-a");
    let b = Fixture::new("split-pin-b");
    let (key_a, _) = split_store_at(&a.root, &shared, 2)
        .persist(&a.start)
        .unwrap();

    // B churns generations through a window of 2, which without pins would
    // evict A's generation and its blobs.
    let store_b = split_store_at(&b.root, &shared, 2);
    for i in 0..4 {
        b.write_module("a.tsx", &format!("export const a = {i};"));
        b.write_build(&format!("bundle-b{i}"));
        store_b.persist(&b.start).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    store_b.join_eviction();
    store_b.prune(DEFAULT_PRUNE_BUDGET_BYTES);

    assert!(shared.join("start-bundle").join(&key_a).is_dir());
    let (stats, _) = split_store_at(&a.root, &shared, 2)
        .restore(&a.start, no_globs)
        .unwrap();
    assert_eq!(stats.key, key_a, "A still restores, blobs included");
}

#[test]
fn stale_pins_stop_protecting_and_are_removed() {
    let shared = shared_base("pin-stale");
    let a = Fixture::new("split-stale-a");
    let b = Fixture::new("split-stale-b");
    let store_a = split_store_at(&a.root, &shared, 2);
    let (key_a, _) = store_a.persist(&a.start).unwrap();
    // A's checkout is gone: its pointers with it, its pin and its
    // generation's recency aged past the freshness window.
    let _ = fs::remove_dir_all(&a.root);
    let old = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    let pin = shared
        .join("start-bundle")
        .join(PINS_DIR)
        .join(&store_a.pin_id);
    set_mtime(&pin, old);
    set_mtime(
        &shared.join("start-bundle").join(&key_a).join(TOUCH_FILE),
        old,
    );

    let store_b = split_store_at(&b.root, &shared, 2);
    for i in 0..4 {
        b.write_module("a.tsx", &format!("export const a = {i};"));
        b.write_build(&format!("bundle-b{i}"));
        store_b.persist(&b.start).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    store_b.join_eviction();

    assert!(
        !shared.join("start-bundle").join(&key_a).is_dir(),
        "a dead worktree's generation is evictable"
    );
    assert!(!pin.is_file(), "the stale pin file itself is cleaned up");
}

/// glob-scopes.json for one call over `patterns`.
fn glob_scopes(patterns: &[String]) -> String {
    serde_json::json!([{ "patterns": patterns, "exhaustive": true, "caseSensitive": true }])
        .to_string()
}

// The bundle's glob patterns are absolute: a shared generation stores them
// root-relative and hands each worktree its own, or B would expand A's
// checkout and its dev gate would watch A's files.
#[test]
fn in_root_globs_rehome_onto_the_restoring_worktree() {
    let shared = shared_base("glob-rehome");
    let a = Fixture::new("split-glob-a");
    let b = Fixture::new("split-glob-b");
    let pattern = |fx: &Fixture| vec![format!("{}/src/*.tsx", fx.root.display())];
    fs::write(a.start.join(GLOB_SCOPES_FILE), glob_scopes(&pattern(&a))).unwrap();
    let (key_a, _) = split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS)
        .persist(&a.start)
        .unwrap();
    let stored = fs::read_to_string(
        shared
            .join("start-bundle")
            .join(&key_a)
            .join(GLOB_SCOPES_FILE),
    )
    .unwrap();
    assert!(
        !stored.contains("split-glob-a"),
        "stored without A's root: {stored}"
    );

    b.clear_start_dir();
    let seen = std::cell::RefCell::new(String::new());
    let (stats, _) = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS)
        .restore(&b.start, |scopes: &str| {
            *seen.borrow_mut() = scopes.to_string();
            Vec::new()
        })
        .unwrap();
    assert_eq!(stats.key, key_a);
    let expect: serde_json::Value = serde_json::from_str(&glob_scopes(&pattern(&b))).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&seen.borrow()).unwrap(),
        expect
    );
    let restored = fs::read_to_string(b.start.join(GLOB_SCOPES_FILE)).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&restored).unwrap(),
        expect
    );
}

// A glob reaching outside the root cannot be rehomed, so its generation is
// keyed to the root that built it: it still restores there, never elsewhere.
#[test]
fn an_out_of_root_glob_keeps_the_generation_to_its_root() {
    let shared = shared_base("glob-pin");
    let a = Fixture::new("split-globpin-a");
    let b = Fixture::new("split-globpin-b");
    let outside = vec!["/elsewhere/shared/*.ts".to_string()];
    fs::write(a.start.join(GLOB_SCOPES_FILE), glob_scopes(&outside)).unwrap();
    let store_a = split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS);
    let (key_a, _) = store_a.persist(&a.start).unwrap();
    a.clear_start_dir();
    assert_eq!(store_a.restore(&a.start, no_globs).unwrap().0.key, key_a);

    b.clear_start_dir();
    let err = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS)
        .restore(&b.start, no_globs)
        .unwrap_err();
    assert!(
        matches!(&err, Miss::NoEntryForKey(k) if *k != key_a),
        "{err:?}"
    );
}

// Inputs only the caller knows (the config the app was started with) key
// the bundle: a generation persisted under one never restores under another.
#[test]
fn the_extra_salt_keys_the_bundle() {
    let fx = Fixture::new("extra-salt");
    let (key, _) = fx
        .store()
        .with_extra_salt(b"config-a")
        .persist(&fx.start)
        .unwrap();
    let (again, _) = fx
        .store()
        .with_extra_salt(b"config-a")
        .persist(&fx.start)
        .unwrap();
    assert_eq!(key, again);
    match fx
        .store()
        .with_extra_salt(b"config-b")
        .restore(&fx.start, no_globs)
    {
        Err(Miss::NoEntryForKey(k)) => assert_ne!(k, key),
        other => panic!("expected key miss, got {other:?}"),
    }
}

// A closure file reached through a symlink out of the root (a linked
// package, a symlinked node_modules) ids by its canonical path, which sorts
// apart from its in-root spelling, and may appear under both spellings. The
// key a persist computes must be the one a restore recomputes from the
// stored closure, or every boot misses.
#[cfg(unix)]
#[test]
fn a_closure_reaching_out_of_the_root_restores_under_its_own_key() {
    let fx = Fixture::new("symlinked");
    let outside = fx
        .root
        .with_file_name(format!("oj-start-bundle-outside-{}", std::process::id()));
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("z.tsx"), "export const z = 1;").unwrap();
    std::os::unix::fs::symlink(outside.join("z.tsx"), fx.module("link.tsx")).unwrap();
    let closure = vec![
        fx.module("a.tsx").display().to_string(),
        fx.module("b.tsx").display().to_string(),
        fx.module("link.tsx").display().to_string(),
        outside.join("z.tsx").display().to_string(),
    ];
    fs::write(
        fx.start.join(CLOSURE_FILE),
        serde_json::to_vec(&closure).unwrap(),
    )
    .unwrap();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    fx.clear_start_dir();
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(
        stats.files, 3,
        "one id for both spellings of the linked file"
    );
    let _ = fs::remove_dir_all(&outside);
}

// A restore into a build dir that never built (another worktree's
// generation) leaves the chunk index a consumer reads and the closure the
// dev rebundle gate consults; the chunks stay in the blob store.
#[test]
fn a_restore_leaves_the_build_dirs_index_and_closure() {
    let shared = shared_base("build-view");
    let a = Fixture::new("view-a");
    let b = Fixture::new("view-b");
    split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS)
        .persist(&a.start)
        .unwrap();
    b.clear_start_dir();
    let _ = fs::remove_file(b.start.join(CHUNK_INDEX_FILE));
    let _ = fs::remove_file(b.start.join(CLOSURE_FILE));
    let (_, pinned) = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS)
        .restore(&b.start, no_globs)
        .unwrap();
    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(b.start.join(CHUNK_INDEX_FILE)).unwrap()).unwrap();
    assert_eq!(index["entry"], "client-entry.js");
    let names: Vec<&str> = index["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert!(names.iter().all(|n| pinned.chunk(n).is_some()), "{names:?}");
    let closure: Vec<String> =
        serde_json::from_slice(&fs::read(b.start.join(CLOSURE_FILE)).unwrap()).unwrap();
    assert_eq!(closure.len(), 2);
    assert!(
        closure.iter().all(|f| f.contains("view-b")),
        "the closure names this worktree's files: {closure:?}"
    );
    assert!(!b.start.join(CHUNKS_DIR).exists(), "no chunk bytes copied");
}

// An attachment travels with its generation: another worktree restoring
// the generation reads it back; another key, a gone generation, or a name
// that is not a plain file name has none.
#[test]
fn attachments_travel_with_their_generation() {
    let shared = shared_base("attach");
    let a = Fixture::new("attach-a");
    let b = Fixture::new("attach-b");
    let store_a = split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS);
    let (key, _) = store_a.persist(&a.start).unwrap();
    assert!(store_a.attach(&key, "rules.json", b"[1]"));
    assert!(
        !store_a.attach("0000", "rules.json", b"[1]"),
        "no such generation"
    );
    assert!(!store_a.attach(&key, "../escape", b"x"), "not a plain name");
    let store_b = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS);
    b.clear_start_dir();
    let (stats, _) = store_b.restore(&b.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(
        store_b.attachment(&key, "rules.json").as_deref(),
        Some(&b"[1]"[..])
    );
    assert_eq!(store_b.attachment(&key, "other.json"), None);
}

// Two worktrees of one app bundle the same closure at the same time (two
// sandboxes booting from one scaffold): both persist the one key at once,
// repeatedly. One generation comes out of it, whole, with every blob its
// manifest names, and either worktree restores it afterwards.
#[test]
fn racing_persists_of_one_closure_commit_one_whole_generation() {
    let shared = shared_base("race-persist");
    let a = Fixture::new("race-persist-a");
    let b = Fixture::new("race-persist-b");
    let keys: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for fx in [&a, &b] {
            let (shared, keys) = (&shared, &keys);
            s.spawn(move || {
                let store = split_store_at(&fx.root, shared, SHARED_KEEP_GENERATIONS);
                for _ in 0..6 {
                    let (key, pinned) = store.persist(&fx.start).expect("persist");
                    assert!(!pinned.is_empty());
                    keys.lock().unwrap().push(key);
                }
                store.join_eviction();
            });
        }
    });
    let keys = keys.into_inner().unwrap();
    assert_eq!(keys.len(), 12);
    assert!(keys.iter().all(|k| *k == keys[0]), "{keys:?}");
    let key = &keys[0];
    let entry = shared.join("start-bundle").join(key);
    let manifest = read_manifest(&entry).expect("a whole manifest");
    for f in manifest.files.values() {
        assert!(
            shared
                .join("start-bundle")
                .join(BLOBS_DIR)
                .join(&f.hash)
                .is_file(),
            "blob {} of the racing generation is missing",
            f.hash
        );
    }
    let leftovers: Vec<String> = fs::read_dir(shared.join("start-bundle"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    for fx in [&a, &b] {
        fx.clear_start_dir();
        let (stats, _) = split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS)
            .restore(&fx.start, no_globs)
            .unwrap();
        assert_eq!(&stats.key, key);
    }
}

// One worktree restores its bundle over and over while another churns
// generations through a window of two, evicting as it goes: the pin the
// restoring root holds keeps its generation and blobs, so no restore ever
// finds a half-evicted entry.
#[test]
fn a_restore_never_loses_to_another_roots_eviction() {
    let shared = shared_base("race-evict");
    let a = Fixture::new("race-evict-a");
    let b = Fixture::new("race-evict-b");
    let (key_a, _) = split_store_at(&a.root, &shared, 2)
        .persist(&a.start)
        .unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let store_b = split_store_at(&b.root, &shared, 2);
            // Never A's sources: a shared key is another story (see below).
            for i in 0..40 {
                b.write_module("a.tsx", &format!("export const a = {i} + 100;"));
                b.write_build(&format!("bundle-b{i}"));
                store_b.persist(&b.start).unwrap();
                store_b.prune(DEFAULT_PRUNE_BUDGET_BYTES);
            }
            store_b.join_eviction();
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        s.spawn(|| {
            let store_a = split_store_at(&a.root, &shared, 2);
            let mut restores = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) || restores == 0 {
                a.clear_start_dir();
                let (stats, pinned) = store_a
                    .restore(&a.start, no_globs)
                    .unwrap_or_else(|miss| panic!("restore {restores} lost to eviction: {miss}"));
                assert_eq!(stats.key, key_a);
                for (name, chunk) in pinned.chunks() {
                    assert!(chunk.path.is_file(), "blob of {name} swept under a pin");
                }
                restores += 1;
            }
        });
    });
}

// Two roots with the same sources bundle to other chunks (a plugin that is
// not deterministic, another machine): the second must not replace the
// generation the first serves live, or the first's chunks vanish from under
// its running server. The second serves its own build dir; a later boot of
// either restores the stored generation, built from the same sources.
#[test]
fn a_generation_another_root_serves_is_not_replaced_from_under_it() {
    let shared = shared_base("no-replace");
    let a = Fixture::new("no-replace-a");
    let b = Fixture::new("no-replace-b");
    let store_a = split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS);
    let (key, pinned_a) = store_a.persist(&a.start).unwrap();
    b.write_build("bundle-other-chunks");
    let store_b = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS);
    let (key_b, pinned_b) = store_b.persist(&b.start).unwrap();
    assert_eq!(key_b, key, "same sources, one key");
    for (name, chunk) in pinned_a.chunks() {
        assert!(chunk.path.is_file(), "A's chunk {name} was swept");
    }
    assert_eq!(
        fs::read_to_string(pinned_b.chunk("client-entry.js").unwrap().path.as_path()).unwrap(),
        "bundle-other-chunks",
        "B serves what it built"
    );
    assert!(
        pinned_b
            .chunk("client-entry.js")
            .unwrap()
            .path
            .starts_with(&b.start),
        "from its own build dir"
    );
    let entry =
        fs::read_to_string(pinned_a.chunk("client-entry.js").unwrap().path.as_path()).unwrap();
    assert_eq!(entry, "bundle-v1", "the stored generation is A's");
    // Either root restores the stored generation afterwards.
    for fx in [&a, &b] {
        fx.clear_start_dir();
        let (stats, pinned) = split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS)
            .restore(&fx.start, no_globs)
            .unwrap();
        assert_eq!(stats.key, key);
        assert_eq!(
            fs::read_to_string(pinned.chunk("client-entry.js").unwrap().path.as_path()).unwrap(),
            "bundle-v1"
        );
    }
    // With A gone (its pin stale), B's rebuild takes the key.
    let old = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    set_mtime(
        &shared
            .join("start-bundle")
            .join(PINS_DIR)
            .join(&store_a.pin_id),
        old,
    );
    b.write_build("bundle-other-chunks");
    let (_, pinned_b) = store_b.persist(&b.start).unwrap();
    assert!(pinned_b
        .chunk("client-entry.js")
        .unwrap()
        .path
        .starts_with(shared.join("start-bundle")));
    assert_eq!(
        fs::read_to_string(pinned_b.chunk("client-entry.js").unwrap().path.as_path()).unwrap(),
        "bundle-other-chunks"
    );
}

// The inputs outside the closure (the config and the files it imports) key
// the bundle by their root-relative name and content: two worktrees with
// the same config agree on the key, other content or a missing file does not.
#[test]
fn files_outside_the_closure_key_the_bundle_worktree_independently() {
    let shared = shared_base("keyed-files");
    let a = Fixture::new("keyed-files-a");
    let b = Fixture::new("keyed-files-b");
    for fx in [&a, &b] {
        fs::write(
            fx.root.join("vite.config.ts"),
            "export default { plugins: [one()] }",
        )
        .unwrap();
    }
    let keyed = |fx: &Fixture| {
        split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS)
            .keyed_by_files(&[fx.root.join("vite.config.ts")])
    };
    let (key_a, _) = keyed(&a).persist(&a.start).unwrap();
    let (key_b, _) = keyed(&b).persist(&b.start).unwrap();
    assert_eq!(key_a, key_b, "same config in two worktrees");
    b.clear_start_dir();
    assert_eq!(keyed(&b).restore(&b.start, no_globs).unwrap().0.key, key_a);
    fs::write(
        b.root.join("vite.config.ts"),
        "export default { plugins: [two()] }",
    )
    .unwrap();
    assert!(
        matches!(keyed(&b).restore(&b.start, no_globs), Err(Miss::NoEntryForKey(k)) if k != key_a),
        "other config content"
    );
    fs::remove_file(b.root.join("vite.config.ts")).unwrap();
    assert!(
        matches!(keyed(&b).restore(&b.start, no_globs), Err(Miss::NoEntryForKey(k)) if k != key_a),
        "a missing file keys as missing"
    );
}

// The shared dir holds every app's generations: a cold worktree's probe
// tries only those keyed under its own salt (its app, mode, tool and
// config), however many another app's crowd the recency window, and still
// restores its own.
#[test]
fn the_cold_probe_skips_generations_of_other_salts() {
    let shared = shared_base("probe-salts");
    let a = Fixture::new("probe-salts-a");
    let (key_a, _) = split_store_at(&a.root, &shared, SHARED_KEEP_GENERATIONS)
        .persist(&a.start)
        .unwrap();
    // Another app's generations, newer than A's, more than the probe tries.
    let other = Fixture::new("probe-salts-other");
    for i in 0..(PROBE_CANDIDATES + 2) {
        other.write_module("a.tsx", &format!("export const a = {i};"));
        other.write_build(&format!("other-{i}"));
        split_store_at(&other.root, &shared, SHARED_KEEP_GENERATIONS)
            .keyed_by("app", "other")
            .persist(&other.start)
            .unwrap();
    }
    let b = Fixture::new("probe-salts-b");
    b.clear_start_dir();
    let store = split_store_at(&b.root, &shared, SHARED_KEEP_GENERATIONS);
    assert_eq!(
        store.recent_generation_keys(PROBE_CANDIDATES),
        vec![key_a.clone()],
        "only generations under this store's salt are candidates"
    );
    let (stats, _) = store.restore(&b.start, no_globs).unwrap();
    assert_eq!(stats.key, key_a);
}

// The files outside the closure key the bundle by identity, length and
// content: a missing file is not an empty one, and two files' contents do
// not run together (`ab`+`c` against `a`+`bc`).
#[test]
fn keyed_by_files_tells_missing_from_empty_and_keeps_file_boundaries() {
    let fx = Fixture::new("keyed-files-boundaries");
    let (x, y) = (fx.root.join("x.txt"), fx.root.join("y.txt"));
    let files = [x.clone(), y.clone()];
    let key = || {
        fx.store()
            .keyed_by_files(&files)
            .persist(&fx.start)
            .unwrap()
            .0
    };
    let missing = key();
    fs::write(&x, b"").unwrap();
    let empty = key();
    assert_ne!(missing, empty, "missing and empty are two inputs");
    fs::write(&x, b"ab").unwrap();
    fs::write(&y, b"c").unwrap();
    let ab_c = key();
    fs::write(&x, b"a").unwrap();
    fs::write(&y, b"bc").unwrap();
    let a_bc = key();
    assert_ne!(ab_c, a_bc, "contents keep their file boundaries");
    assert_eq!(a_bc, key(), "the same inputs key the same");
}

// Sandboxes run their app at one path (say /app) over one shared store. Two
// of them are two processes with one root hash: with one pin file between
// them, the second's pin named only its own generation, and the first's
// chunks were swept from under its running server.
#[test]
fn two_servers_at_one_root_path_keep_their_own_pins() {
    let shared = shared_base("same-path");
    let fx = Fixture::new("same-path");
    let local_a = shared.join("sandbox-a/.oj-cache/start-bundle");
    let local_b = shared.join("sandbox-b/.oj-cache/start-bundle");
    let store_a = StartBundleStore::at_dirs(
        &fx.root,
        shared.join("start-bundle"),
        local_a,
        SHARED_KEEP_GENERATIONS,
        "0.0.1-test",
        VerifyMode::Standard,
        "development",
    );
    // B is another process: its own pin session.
    let store_b = StartBundleStore::at_dirs(
        &fx.root,
        shared.join("start-bundle"),
        local_b,
        SHARED_KEEP_GENERATIONS,
        "0.0.1-test",
        VerifyMode::Standard,
        "development",
    )
    .pin_session("other-process");
    assert_ne!(store_a.pin_id, store_b.pin_id);
    assert_eq!(
        store_a.pin_id.split('-').next(),
        store_b.pin_id.split('-').next(),
        "one root hash"
    );

    let (key_a, pinned_a) = store_a.persist(&fx.start).unwrap();
    // B churns one more generation than the window holds, each a distinct
    // closure, while A serves its generation live.
    for i in 0..=SHARED_KEEP_GENERATIONS {
        fx.write_module("a.tsx", &format!("export const a = {i} + 1000;"));
        fx.write_build(&format!("bundle-b{i}"));
        store_b.persist(&fx.start).unwrap();
    }
    store_b.join_eviction();
    store_b.prune(DEFAULT_PRUNE_BUDGET_BYTES);

    assert!(
        shared.join("start-bundle").join(&key_a).is_dir(),
        "A's generation survives B's window"
    );
    for (name, chunk) in pinned_a.chunks() {
        assert!(chunk.path.is_file(), "A's chunk {name} was swept");
    }
    let pins = fs::read_dir(shared.join("start-bundle").join(PINS_DIR))
        .unwrap()
        .count();
    assert_eq!(pins, 2, "one pin per process");

    // A idle for a long time refreshes its pin without persisting.
    let pin_a = shared
        .join("start-bundle")
        .join(PINS_DIR)
        .join(&store_a.pin_id);
    let old = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    set_mtime(&pin_a, old);
    store_a.refresh_pin();
    let age = fs::metadata(&pin_a).unwrap().modified().unwrap();
    assert!(age.duration_since(old).unwrap() > Duration::from_secs(24 * 60 * 60));
    assert_eq!(fs::read_to_string(&pin_a).unwrap().trim(), key_a);
}

// The window counts the generations of one salt: another app (here another
// mode) churning through the shared dir never evicts this one's generations,
// pinned or not. The byte budget is what bounds the directory as a whole.
#[test]
fn the_generation_window_is_per_salt() {
    let shared = shared_base("window-salt");
    let a = Fixture::new("window-salt-a");
    let b = Fixture::new("window-salt-b");
    let store_a = split_store_at(&a.root, &shared, 2);
    let (key_a, _) = store_a.persist(&a.start).unwrap();
    // A is gone: no pin protects its generation.
    let _ = fs::remove_file(
        shared
            .join("start-bundle")
            .join(PINS_DIR)
            .join(&store_a.pin_id),
    );
    let local_b = crate::cache_root(&b.root).join("start-bundle");
    let store_b = StartBundleStore::at_dirs(
        &b.root,
        shared.join("start-bundle"),
        local_b,
        2,
        "0.0.1-test",
        VerifyMode::Standard,
        "staging",
    );
    for i in 0..4 {
        b.write_module("a.tsx", &format!("export const a = {i};"));
        b.write_build(&format!("bundle-b{i}"));
        store_b.persist(&b.start).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    store_b.join_eviction();
    assert!(
        shared.join("start-bundle").join(&key_a).is_dir(),
        "another salt's window leaves A's generation alone"
    );
    let own = fs::read_dir(shared.join("start-bundle"))
        .unwrap()
        .flatten()
        .filter(is_generation_dir)
        .filter(|e| read_manifest(&e.path()).is_some_and(|m| m.salt_id == store_b.salt_id()))
        .count();
    assert_eq!(own, 2, "B's own window holds");
    // The same churn under A's salt does evict it.
    let store_b_dev = split_store_at(&b.root, &shared, 2);
    for i in 0..4 {
        b.write_module("a.tsx", &format!("export const a = {i} + 50;"));
        b.write_build(&format!("bundle-b-dev{i}"));
        store_b_dev.persist(&b.start).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    store_b_dev.join_eviction();
    assert!(!shared.join("start-bundle").join(&key_a).is_dir());
}

/// Three generations of one root, persisted in turn: the keys oldest first,
/// `current` naming the last.
fn three_generations(fx: &Fixture, store: &StartBundleStore) -> Vec<String> {
    let mut keys = Vec::new();
    for i in 0..3 {
        fx.write_module("a.tsx", &format!("export const a = {i} + 7000;"));
        fx.write_build(&format!("bundle-{i}"));
        keys.push(store.persist(&fx.start).unwrap().0);
        std::thread::sleep(Duration::from_millis(20));
    }
    store.join_eviction();
    keys
}

fn plant_pin(shared: &Path, name: &str, key: &str, age: Duration) -> PathBuf {
    let pins = shared.join("start-bundle").join(PINS_DIR);
    fs::create_dir_all(&pins).unwrap();
    let pin = pins.join(name);
    fs::write(&pin, key).unwrap();
    set_mtime(&pin, SystemTime::now() - age);
    pin
}

fn generation_dirs(shared: &Path) -> Vec<String> {
    fs::read_dir(shared.join("start-bundle"))
        .unwrap()
        .flatten()
        .filter(is_generation_dir)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

// A fleet of short-lived processes leaves a pin per boot behind. Aged past
// PIN_MAX_AGE they protect nothing: the budget prune evicts what they named
// and sweeps the pile, one scan.
#[test]
fn a_pile_of_aged_pins_holds_nothing_over_the_budget() {
    let shared = shared_base("pin-pile");
    let fx = Fixture::new("pin-pile");
    let store = split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS);
    let keys = three_generations(&fx, &store);
    for i in 0..1000 {
        plant_pin(
            &shared,
            &format!("{i:016x}-0-1-gone"),
            &keys[i % 2],
            Duration::from_secs(2 * 60 * 60),
        );
    }
    let started = Instant::now();
    store.prune(1);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a thousand pins scanned in {:?}",
        started.elapsed()
    );
    assert_eq!(
        generation_dirs(&shared),
        vec![keys[2].clone()],
        "only current survives a budget of one byte"
    );
    let pins = fs::read_dir(shared.join("start-bundle").join(PINS_DIR))
        .unwrap()
        .count();
    assert_eq!(pins, 1, "the aged pins are gone, this process's stays");
}

// A pin names its process: one of this boot that is no longer running is
// ignored and removed at once, one still running is honored however the
// store was opened.
#[test]
fn a_pin_of_a_dead_process_is_ignored_and_a_live_one_honored() {
    if boot_token() == "0" {
        return;
    }
    let shared = shared_base("pin-pids");
    let fx = Fixture::new("pin-pids");
    let store = split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS);
    let keys = three_generations(&fx, &store);
    let root = store.pin_id.split('-').next().unwrap().to_string();
    let dead = plant_pin(
        &shared,
        &format!("{root}-{}-2147483646-dead", boot_token()),
        &keys[0],
        Duration::ZERO,
    );
    let live = plant_pin(
        &shared,
        &format!("{root}-{}-{}-live", boot_token(), std::process::id()),
        &keys[1],
        Duration::ZERO,
    );
    store.prune(1);
    let mut left = generation_dirs(&shared);
    left.sort();
    let mut expected = vec![keys[1].clone(), keys[2].clone()];
    expected.sort();
    assert_eq!(
        left, expected,
        "the dead pin's generation went, the live one stayed"
    );
    assert!(!dead.is_file(), "the dead pin is removed");
    assert!(live.is_file(), "the live pin is kept");
}

// A pin from another boot (or another pid namespace) names a pid this
// machine cannot look up: it is honored until it ages out, then dropped.
#[test]
fn a_pin_from_another_boot_is_honored_until_it_ages() {
    let shared = shared_base("pin-boot");
    let fx = Fixture::new("pin-boot");
    let store = split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS);
    let keys = three_generations(&fx, &store);
    let root = store.pin_id.split('-').next().unwrap().to_string();
    let name = format!("{root}-deadbeef0000-2147483646-elsewhere");
    let pin = plant_pin(&shared, &name, &keys[0], Duration::ZERO);
    store.prune(1);
    assert!(
        shared.join("start-bundle").join(&keys[0]).is_dir(),
        "a fresh pin of another boot protects"
    );
    assert!(pin.is_file());
    set_mtime(&pin, SystemTime::now() - Duration::from_secs(2 * 60 * 60));
    store.prune(1);
    assert!(
        !shared.join("start-bundle").join(&keys[0]).is_dir(),
        "aged past PIN_MAX_AGE it protects nothing"
    );
    assert!(!pin.is_file());
}

// refresh_pin re-stamps the pin on the hour scale PIN_MAX_AGE now runs at,
// and release_pin takes it away on a clean shutdown, leaving `current`.
#[test]
fn a_pin_is_refreshed_on_a_timer_and_released_on_shutdown() {
    let shared = shared_base("pin-refresh");
    let fx = Fixture::new("pin-refresh");
    let store = split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS);
    let (key, _) = store.persist(&fx.start).unwrap();
    let pin = shared
        .join("start-bundle")
        .join(PINS_DIR)
        .join(&store.pin_id);
    assert!(PIN_MAX_AGE <= Duration::from_secs(60 * 60));
    assert!(
        PIN_REFRESH_EVERY * 3 <= PIN_MAX_AGE,
        "a missed refresh or two is survivable"
    );
    set_mtime(
        &pin,
        SystemTime::now() - PIN_MAX_AGE - Duration::from_secs(60),
    );
    store.refresh_pin();
    let age = fs::metadata(&pin)
        .unwrap()
        .modified()
        .unwrap()
        .elapsed()
        .unwrap();
    assert!(age < Duration::from_secs(60), "re-stamped: {age:?}");
    assert_eq!(fs::read_to_string(&pin).unwrap().trim(), key);
    store.release_pin();
    assert!(!pin.is_file(), "released");
    assert_eq!(read_current(&store.local).as_deref(), Some(key.as_str()));
    assert!(
        split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS)
            .restore(&fx.start, no_globs)
            .is_ok(),
        "the next boot still restores"
    );
}

// The touch file is rewritten in a shared directory: a symlink planted
// there is replaced, never followed to its target.
#[test]
fn touching_an_entry_never_follows_a_symlink() {
    let shared = shared_base("touch-link");
    let fx = Fixture::new("touch-link");
    let store = split_store_at(&fx.root, &shared, SHARED_KEEP_GENERATIONS);
    let (key, _) = store.persist(&fx.start).unwrap();
    let entry = shared.join("start-bundle").join(&key);
    let victim = fx.root.join("victim");
    fs::write(&victim, b"precious").unwrap();
    fs::remove_file(entry.join(TOUCH_FILE)).unwrap();
    std::os::unix::fs::symlink(&victim, entry.join(TOUCH_FILE)).unwrap();
    touch(&entry);
    assert_eq!(fs::read(&victim).unwrap(), b"precious");
    let meta = fs::symlink_metadata(entry.join(TOUCH_FILE)).unwrap();
    assert!(meta.is_file(), "the link was replaced by a plain file");
}
