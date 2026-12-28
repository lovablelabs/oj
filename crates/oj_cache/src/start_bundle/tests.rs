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

    fn store(&self) -> StartBundleStore {
        StartBundleStore::new(&self.root, "0.0.1-test", VerifyMode::Standard)
    }

    fn full_store(&self) -> StartBundleStore {
        StartBundleStore::new(&self.root, "0.0.1-test", VerifyMode::Full)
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

fn no_globs(_: &Path) -> Vec<PathBuf> {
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
    let members = |scopes: &Path| {
        assert!(fs::read_to_string(scopes).unwrap().contains("src/*.tsx"));
        let mut files: Vec<PathBuf> = fs::read_dir(&src)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        files
    };
    assert!(fx.store().restore(&fx.start, members).is_ok());
    assert_eq!(
        fs::read_to_string(fx.start.join(GLOB_SCOPES_FILE)).unwrap(),
        r#"[{"patterns":["src/*.tsx"]}]"#,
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
    let other_version =
        StartBundleStore::new(&fx.root, "9.9.9", VerifyMode::Standard).persist(&fx.start);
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
    let staging = |root: &Path| {
        StartBundleStore::for_mode(root, "0.0.1-test", VerifyMode::Standard, "staging")
    };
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
    let digests = memo::verified_digests(&files, None);
    fx.write_module("a.tsx", "export const a = 7;");
    set_mtime(
        &fx.module("a.tsx"),
        SystemTime::now() - Duration::from_secs(60),
    );
    let memo = memo::build_memo(&files, &digests);
    let again = memo::verified_digests(&files, Some(&memo));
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
    let memo_path = fx.entry_dir(&key).join(MEMO_FILE);
    fs::remove_file(&memo_path).unwrap();
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(stats.rehashed, 2, "no memo: every file is hashed");
    assert!(memo_path.is_file(), "successful restore rewrites the memo");
    let (again, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(again.rehashed, 0, "healed memo verifies by stat alone");
}

#[test]
fn untrusted_current_cannot_select_cleanup_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = StartBundleStore::new(tmp.path(), "pointer-test", VerifyMode::Standard);
    store.dir = tmp.path().join("cache/start-bundle");
    let outside = tmp.path().join("outside");
    let start = tmp.path().join("start");
    fs::create_dir_all(&store.dir).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&start).unwrap();
    fs::write(outside.join("sentinel"), b"keep").unwrap();
    fs::write(store.dir.join("sentinel"), b"keep").unwrap();
    let pointers = [
        outside.to_str().unwrap().to_string(),
        "../../outside".into(),
        "../..".into(),
        "..".into(),
        ".".into(),
        "".into(),
        " \n\t".into(),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
        format!("{}/../..", "a".repeat(64)),
    ];
    for closure in [None, Some("not json"), Some("[]")] {
        match closure {
            Some(text) => fs::write(outside.join(CLOSURE_FILE), text).unwrap(),
            None => {
                let _ = fs::remove_file(outside.join(CLOSURE_FILE));
            }
        }
        for pointer in &pointers {
            fs::write(store.dir.join(CURRENT_FILE), pointer).unwrap();
            assert_eq!(
                store.restore(&start, |_| panic!("invalid pointer reached glob lookup")),
                Err(Miss::NoPreviousBuild),
                "{pointer:?}"
            );
            assert_eq!(read_current(&store.dir), None, "{pointer:?}");
            assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"keep");
            assert_eq!(fs::read(store.dir.join("sentinel")).unwrap(), b"keep");
        }
    }
}

#[test]
fn valid_current_only_removes_its_corrupt_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = StartBundleStore::new(tmp.path(), "pointer-valid", VerifyMode::Standard);
    store.dir = tmp.path().join("store");
    let key = "0123456789abcdef".repeat(4);
    let entry = store.dir.join(&key);
    fs::create_dir_all(&store.dir).unwrap();
    fs::write(store.dir.join("sentinel"), b"keep").unwrap();
    for closure in [None, Some("not json"), Some("[]")] {
        fs::create_dir_all(&entry).unwrap();
        if let Some(text) = closure {
            fs::write(entry.join(CLOSURE_FILE), text).unwrap();
        }
        fs::write(store.dir.join(CURRENT_FILE), format!(" {key}\n")).unwrap();
        assert_eq!(read_current(&store.dir).as_deref(), Some(key.as_str()));
        assert_eq!(
            store.restore(tmp.path(), no_globs),
            Err(Miss::ClosureUnreadable)
        );
        assert!(!entry.exists());
        assert_eq!(fs::read(store.dir.join("sentinel")).unwrap(), b"keep");
    }
}

#[test]
fn persist_and_prune_ignore_untrusted_generation_paths() {
    let fx = Fixture::new("pointer-persist-prune");
    let tmp = tempfile::tempdir().unwrap();
    let mut store = fx.store();
    store.dir = tmp.path().join("cache/start-bundle");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&store.dir).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join(MEMO_FILE), b"not json").unwrap();
    fs::write(store.dir.join(CURRENT_FILE), "../../outside").unwrap();
    let unknown = store.dir.join("not-a-generation");
    fs::create_dir(&unknown).unwrap();
    fs::write(unknown.join("sentinel"), b"keep").unwrap();
    let (key, _) = store.persist(&fx.start).unwrap();
    store.join_eviction();
    assert_eq!(fs::read(outside.join(MEMO_FILE)).unwrap(), b"not json");
    assert_eq!(read_current(&store.dir).as_deref(), Some(key.as_str()));
    assert_eq!(store.restore(&fx.start, no_globs).unwrap().0.key, key);
    store.prune(0);
    store.enforce_window(1);
    store.join_eviction();
    assert_eq!(fs::read(unknown.join("sentinel")).unwrap(), b"keep");
    assert!(store.restore(&fx.start, no_globs).is_ok());
}

#[cfg(unix)]
#[test]
fn generation_symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let fx = Fixture::new("pointer-symlink");
    let tmp = tempfile::tempdir().unwrap();
    let mut store = fx.store();
    store.dir = tmp.path().join("store");
    let (key, _) = store.persist(&fx.start).unwrap();
    store.join_eviction();
    let outside = tmp.path().join("outside");
    fs::rename(store.dir.join(&key), &outside).unwrap();
    fs::write(outside.join(MEMO_FILE), b"not json").unwrap();
    symlink(&outside, store.dir.join(&key)).unwrap();
    assert_eq!(store.restore(&fx.start, no_globs), Err(Miss::NoPreviousBuild));
    assert!(store.persist(&fx.start).is_none());
    store.prune(0);
    store.enforce_window(0);
    store.join_eviction();
    assert_eq!(fs::read(outside.join(MEMO_FILE)).unwrap(), b"not json");
    assert!(fs::symlink_metadata(store.dir.join(&key)).unwrap().is_symlink());
}

#[test]
fn manifest_hashes_cannot_select_blob_cleanup_targets() {
    let fx = Fixture::new("manifest-paths");
    let tmp = tempfile::tempdir().unwrap();
    let mut store = fx.store();
    store.dir = tmp.path().join("store");
    let outside = tmp.path().join("outside-sentinel");
    fs::write(&outside, b"keep").unwrap();
    let poison = |key: &str, hash: &str| {
        let path = store.dir.join(key).join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["files"]["client-entry.js"]["hash"] = serde_json::json!(hash);
        manifest["files"]["client-entry.js"]["size"] = serde_json::json!(0);
        fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    };
    for hash in [outside.to_str().unwrap(), "../../outside-sentinel"] {
        let (key, _) = store.persist(&fx.start).unwrap();
        store.join_eviction();
        poison(&key, hash);
        assert_eq!(store.restore(&fx.start, no_globs), Err(Miss::EntryCorrupt(key)));
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    }
    let (old, _) = store.persist(&fx.start).unwrap();
    store.join_eviction();
    fx.write_module("a.tsx", "export const a = 23;");
    fx.write_build("bundle-v2");
    store.persist(&fx.start).unwrap();
    store.join_eviction();
    poison(&old, outside.to_str().unwrap());
    store.enforce_window(1);
    store.join_eviction();
    assert!(!store.dir.join(old).exists());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
    assert!(store.restore(&fx.start, no_globs).is_ok());
}

#[test]
fn closure_reads_and_hashing_are_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    let bytes = vec![42; 150_000];
    fs::write(&input, &bytes).unwrap();
    assert_eq!(hash_file(&input), Some(blake3::hash(&bytes)));
    assert!(read_regular_file(&input, 32).is_none());
    assert_eq!(read_regular_file(&input, bytes.len() as u64).unwrap(), bytes);
    let oversized = tmp.path().join("oversized");
    fs::File::create(&oversized)
        .unwrap()
        .set_len(MAX_HASH_FILE_BYTES + 1)
        .unwrap();
    assert!(hash_file(&oversized).is_none());
    assert_eq!(verified_digests(&[oversized], None).hashes, vec![None]);
    assert!(hash_file(tmp.path()).is_none());
    let closure = tmp.path().join(CLOSURE_FILE);
    fs::File::create(&closure)
        .unwrap()
        .set_len(MAX_CLOSURE_BYTES + 1)
        .unwrap();
    assert!(read_closure(&closure).is_none());
}

#[cfg(unix)]
#[test]
fn special_closure_inputs_cannot_be_hashed_or_memoized() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("socket");
    let _listener = UnixListener::bind(&socket).unwrap();
    let device_link = tmp.path().join("device-link");
    symlink("/dev/null", &device_link).unwrap();
    let paths = vec![PathBuf::from("/dev/null"), device_link, socket];
    let mut entries = serde_json::Map::new();
    for path in &paths {
        let meta = fs::metadata(path).unwrap();
        entries.insert(
            path.to_str().unwrap().to_string(),
            serde_json::json!({
                "size": meta.len(),
                "mtime_ns": mtime_ns(&meta).unwrap(),
                "digest": blake3::hash(b"").to_hex().to_string(),
            }),
        );
        assert!(hash_file(path).is_none());
    }
    fs::write(
        tmp.path().join(MEMO_FILE),
        serde_json::to_vec(&serde_json::json!({
            "written_at_ns": now_ns(),
            "files": entries,
        }))
        .unwrap(),
    )
    .unwrap();
    let memo = read_memo(tmp.path()).unwrap();
    assert!(verified_digests(&paths, Some(&memo)).hashes.iter().all(Option::is_none));
    let source = tmp.path().join("source");
    let source_link = tmp.path().join("source-link");
    fs::write(&source, b"source").unwrap();
    symlink(&source, &source_link).unwrap();
    assert_eq!(hash_file(&source_link), Some(blake3::hash(b"source")));
}

#[test]
fn corrupt_memo_is_dropped_and_falls_back() {
    let fx = Fixture::new("memo-corrupt");
    fx.settle_modules();
    let (key, _) = fx.store().persist(&fx.start).unwrap();
    let memo_path = fx.entry_dir(&key).join(MEMO_FILE);
    fs::write(&memo_path, b"{ not json").unwrap();
    let (stats, _) = fx.store().restore(&fx.start, no_globs).unwrap();
    assert_eq!(stats.key, key);
    assert_eq!(stats.rehashed, 2);
}
