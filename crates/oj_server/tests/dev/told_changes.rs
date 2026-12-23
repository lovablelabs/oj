// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `BuiltApp::notify_changed`: a host's told changes take the watcher's own
//! road. Told paths name files no watcher sees change (the files are not
//! touched), so every event here is the telling's and none the platform's.

use std::path::PathBuf;
use std::time::Duration;

use crate::{serve, App};

fn next_event(rx: &std::sync::mpsc::Receiver<notify::Event>) -> notify::Event {
    rx.recv_timeout(Duration::from_secs(10))
        .expect("a told change reaches the feed")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_told_change_reaches_the_feed_by_its_kind_with_its_path_under_the_root() {
    let app = App::new(&[
        (
            "index.html",
            "<script type=module src=/src/main.ts></script>",
        ),
        ("src/main.ts", "export const a = 1;\n"),
        ("src/gone.ts", "export const g = 1;\n"),
    ]);
    let server = serve(app.dev()).await;
    let root = server.built.root.clone();
    let rx = server.built.watch_feed.subscribe();

    server.built.notify_changed(&oj_server::FileChanges {
        modified: vec![PathBuf::from("src/main.ts")],
        ..Default::default()
    });
    let ev = next_event(&rx);
    assert!(
        matches!(ev.kind, notify::EventKind::Modify(_)),
        "{:?}",
        ev.kind
    );
    assert_eq!(ev.paths, vec![root.join("src/main.ts")]);

    server.built.notify_changed(&oj_server::FileChanges {
        created: vec![root.join("src/new.ts")],
        removed: vec![PathBuf::from("src/gone.ts")],
        ..Default::default()
    });
    let first = next_event(&rx);
    let second = next_event(&rx);
    let (created, removed) = if matches!(first.kind, notify::EventKind::Create(_)) {
        (first, second)
    } else {
        (second, first)
    };
    assert!(
        matches!(created.kind, notify::EventKind::Create(_)),
        "{:?}",
        created.kind
    );
    assert_eq!(created.paths, vec![root.join("src/new.ts")]);
    assert!(
        matches!(removed.kind, notify::EventKind::Remove(_)),
        "{:?}",
        removed.kind
    );
    assert_eq!(removed.paths, vec![root.join("src/gone.ts")]);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_absolute_told_path_through_a_symlink_is_read_as_the_root_is() {
    let app = App::new(&[
        (
            "index.html",
            "<script type=module src=/src/main.ts></script>",
        ),
        ("src/main.ts", "export const a = 1;\n"),
    ]);
    // The host spells the root through a link (iOS hands /var/... for
    // /private/var/...); the server holds the canonical root.
    let link = app.root.parent().unwrap().join(format!(
        "{}-link",
        app.root.file_name().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&app.root, &link).unwrap();
    let server = serve(app.dev()).await;
    let root = server.built.root.clone();
    assert_ne!(root, link);
    let rx = server.built.watch_feed.subscribe();

    server.built.notify_changed(&oj_server::FileChanges {
        modified: vec![link.join("src/main.ts")],
        removed: vec![link.join("src/never.ts")],
        ..Default::default()
    });
    let first = next_event(&rx);
    let second = next_event(&rx);
    let mut paths: Vec<PathBuf> = first.paths.into_iter().chain(second.paths).collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![root.join("src/main.ts"), root.join("src/never.ts")]
    );
    let _ = std::fs::remove_file(&link);
}
