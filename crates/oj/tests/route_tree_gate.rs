// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The router-generator versions the fixtures run are inside the gate that
//! picks oj's own route tree generator (`NATIVE_ROUTE_TREE_MINORS` in
//! src/start_dev.rs: the 1.x minors whose output the port follows). The
//! Start tests take oj's generator for granted; an `npm ci` bump of a
//! fixture past the gate would quietly hand them the package's generator
//! instead, and a refresh of the parity copy past it would check the port
//! against a version the gate does not admit. `oj` is a binary crate, so the
//! gate is read off the source line that declares it.
//!
//! Without a fixture installed its check skips, unless `OJ_REQUIRE_FIXTURES`.

use std::path::{Path, PathBuf};

fn crate_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// The gate's minors, read off `const NATIVE_ROUTE_TREE_MINORS: ... =
/// A..=B;` in src/start_dev.rs.
fn gate() -> std::ops::RangeInclusive<u64> {
    let source = std::fs::read_to_string(crate_dir().join("src/start_dev.rs")).unwrap();
    let line = source
        .lines()
        .find(|l| l.starts_with("const NATIVE_ROUTE_TREE_MINORS:"))
        .expect("src/start_dev.rs declares NATIVE_ROUTE_TREE_MINORS");
    let range = line
        .split_once(" = ")
        .map(|(_, r)| r.trim().trim_end_matches(';'))
        .expect("the gate is a range literal");
    let (start, end) = range
        .split_once("..=")
        .expect("the gate is an inclusive range");
    start.trim().parse().unwrap()..=end.trim().parse().unwrap()
}

/// `(major, minor)` of a version string.
fn major_minor(version: &str) -> (u64, u64) {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u64>().unwrap());
    (parts.next().unwrap(), parts.next().unwrap())
}

/// The installed @tanstack/router-generator version of a fixture app, or
/// None without the install.
fn installed_router_generator(fixture: &str) -> Option<String> {
    let manifest = crate_dir().join(format!(
        "../../e2e/fixtures/{fixture}/node_modules/@tanstack/router-generator/package.json"
    ));
    let manifest = std::fs::read_to_string(manifest).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    Some(manifest["version"].as_str()?.to_string())
}

#[test]
fn the_fixtures_router_generators_are_inside_the_native_gate() {
    let gate = gate();
    assert!(gate.start() <= gate.end(), "the gate {gate:?} is empty");
    let mut checked = Vec::new();
    for fixture in ["start-app", "start-config-package"] {
        let Some(version) = installed_router_generator(fixture) else {
            assert!(
                std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
                "OJ_REQUIRE_FIXTURES is set but the {fixture} fixture is not installed"
            );
            eprintln!("skipping {fixture}: npm ci --prefix e2e/fixtures/{fixture}");
            continue;
        };
        let (major, minor) = major_minor(&version);
        assert!(
            major == 1 && gate.contains(&minor),
            "e2e/fixtures/{fixture} installs @tanstack/router-generator {version}, outside the \
             1.{}..=1.{} gate of oj's route tree generator (NATIVE_ROUTE_TREE_MINORS in \
             crates/oj/src/start_dev.rs): the Start tests would run the package's generator \
             instead; check the port against that version and raise the gate, or pin the \
             fixture back",
            gate.start(),
            gate.end()
        );
        checked.push((fixture, version));
    }
    eprintln!("checked: {checked:?}");

    // The parity copy's version is what the gate's upper bound was checked
    // against: a refresh past the gate is a port to check and a bound to
    // raise together.
    let copy = std::fs::read_to_string(
        crate_dir().join("../../e2e/fixtures/tanstack-router-tests/VERSION"),
    )
    .unwrap();
    let (major, minor) = major_minor(copy.trim().trim_start_matches('v'));
    assert!(
        major == 1 && gate.contains(&minor),
        "e2e/fixtures/tanstack-router-tests is the copy of {} but oj's route tree generator \
         is gated to 1.{}..=1.{} (NATIVE_ROUTE_TREE_MINORS in crates/oj/src/start_dev.rs): \
         once the parity tests pass on the copy, raise the gate to it",
        copy.trim(),
        gate.start(),
        gate.end()
    );
}
