// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj store verify`: the binary runs two sessions on the store, prints the
//! counts and exits 0 when every hit reproduced, 1 when a module did not,
//! 2 when there is no store directory to run on.

use std::path::Path;
use std::process::{Command, Output};

const INDEX: &str =
    "<!doctype html><html><body><script type=\"module\" src=\"/src/main.ts\"></script></body></html>";

/// A transform whose output carries a fresh random stamp.
const STAMPING_CONFIG: &str = r#"export default {
  plugins: [{
    name: "stamping",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      return { code: code + "\n// stamp " + Math.random() + "\n", map: null };
    },
  }],
};
"#;

fn app(root: &Path, config: Option<&str>) {
    let mut files = vec![
        ("package.json", r#"{"name":"verify-app","type":"module"}"#),
        ("index.html", INDEX),
        (
            "src/main.ts",
            "import { util } from \"./util\";\nexport const main = util + \"-main\";\n",
        ),
        ("src/util.ts", "export const util: string = \"util\";\n"),
    ];
    if let Some(config) = config {
        files.push(("vite.config.mjs", config));
    }
    for (file, body) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

fn verify(args: &[&str], cwd: &Path, store: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oj"));
    cmd.arg("store").arg("verify").args(args).current_dir(cwd);
    cmd.env_remove("OJ_STORE_REMOTE")
        .env_remove("OJ_STORE_PUSH")
        .env_remove("OJ_STORE_DIR");
    if let Some(store) = store {
        cmd.env("OJ_STORE_DIR", store);
    }
    cmd.output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn entries_under(dir: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            n += entries_under(&e.path());
        } else if e.path().extension().is_some_and(|x| x == "json") {
            n += 1;
        }
    }
    n
}

#[test]
fn a_pure_app_reproduces_and_the_command_passes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    let store = tmp.path().join("store");
    app(&root, None);
    let out = verify(&[root.to_str().unwrap()], tmp.path(), Some(&store));
    let log = text(&out);
    assert!(out.status.success(), "oj store verify failed:\n{log}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("first session: 2 modules compiled\n"),
        "{log}"
    );
    assert!(
        stdout.contains(
            "second session: 2 modules, 2 served from the store and recompiled, 0 compiled afresh (not shareable)\n"
        ),
        "{log}"
    );
    assert!(stdout.ends_with("  every hit reproduced\n"), "{log}");
    assert_eq!(
        entries_under(&store.join("v1").join("modules")),
        2,
        "one entry per module, in the store the command was pointed at"
    );
    assert!(
        !root.join("node_modules").exists(),
        "the command installs nothing"
    );
}

#[test]
fn an_impure_plugin_fails_the_command_and_names_the_module() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    let store = tmp.path().join("store");
    app(&root, Some(STAMPING_CONFIG));
    let out = verify(&[root.to_str().unwrap()], tmp.path(), Some(&store));
    let log = text(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("  diverged: /src/main.ts: code differs from line "),
        "{log}"
    );
    assert!(stdout.contains("(plugins: stamping)"), "{log}");
    assert!(stdout.ends_with("  1 modules did not reproduce\n"), "{log}");
    assert!(
        !stdout.contains("diverged: /src/util.ts"),
        "the pure module is not blamed:\n{log}"
    );
    assert_eq!(
        entries_under(&store.join("v1").join("modules")),
        2,
        "the divergent recompile is not persisted beside the entry"
    );
}

#[test]
fn the_root_defaults_to_the_current_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    let store = tmp.path().join("store");
    app(&root, None);
    let out = verify(&[], &root, Some(&store));
    let log = text(&out);
    assert!(out.status.success(), "{log}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("every hit reproduced"),
        "{log}"
    );
}

#[test]
fn without_a_store_directory_the_command_is_a_usage_error() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    app(&root, None);
    let out = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("store")
        .arg("verify")
        .arg(&root)
        .current_dir(tmp.path())
        .env_remove("OJ_STORE_DIR")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("HOME")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("store verify: no store directory"),
        "{}",
        text(&out)
    );
}

#[test]
fn a_missing_root_is_an_error_not_a_run() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let out = verify(&["nowhere"], tmp.path(), Some(&store));
    assert!(!out.status.success());
    assert!(text(&out).contains("app root not found"), "{}", text(&out));
    assert!(!store.exists(), "no session ran: nothing was stored");
}
