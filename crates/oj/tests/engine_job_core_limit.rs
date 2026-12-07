// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! An engine job child leaves no core file: a config evaluation that aborts
//! must end at once, not after the kernel has written the engine's heap to
//! a core nobody reads. The child reports its own limits through /proc, so
//! the test is Linux-only; it raises the test process's soft limit first so
//! the child's zero is the child's doing, and expects the hard limit kept.

#![cfg(target_os = "linux")]

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn an_engine_job_child_has_a_zero_soft_core_limit_and_the_inherited_hard_one() {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit/setrlimit with valid pointers to an owned rlimit.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_CORE, &mut limits), 0);
        if limits.rlim_max == 0 {
            eprintln!("skipping: the hard core limit is 0 here, a child could not dump anyway");
            return;
        }
        limits.rlim_cur = limits.rlim_max;
        assert_eq!(libc::setrlimit(libc::RLIMIT_CORE, &limits), 0);
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("package.json"),
        r#"{"name":"fx","version":"1.0.0","type":"module"}"#,
    )
    .unwrap();
    let module = dir.path().join("limits.mjs");
    std::fs::write(
        &module,
        r#"import { readFileSync } from "node:fs";
export function run() {
  return readFileSync("/proc/self/limits", "utf8");
}
"#,
    )
    .unwrap();
    let result = dir.path().join("result.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("engine-job")
        .arg(&module)
        .arg("--root")
        .arg(dir.path())
        .arg("--export")
        .arg("run")
        .arg("--timeout-secs")
        .arg("60")
        .arg("--result")
        .arg(&result)
        .env("OJ_PARENT_PID", std::process::id().to_string())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{}").unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}");

    let envelope: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&result).unwrap()).unwrap();
    let text = envelope["value"]
        .as_str()
        .unwrap_or_else(|| panic!("{envelope}"));
    let line = text
        .lines()
        .find(|l| l.starts_with("Max core file size"))
        .unwrap_or_else(|| panic!("{text}"));
    let mut fields = line["Max core file size".len()..].split_whitespace();
    let (soft, hard) = (fields.next().unwrap(), fields.next().unwrap());
    assert_eq!(soft, "0", "{line}");
    assert_ne!(hard, "0", "the hard limit is the inherited one\n{line}");
}
