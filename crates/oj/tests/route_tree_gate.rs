// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The router-generator and router-plugin versions the fixtures run are
//! inside the gates that pick oj's own route tree generator
//! (`NATIVE_ROUTE_TREE_MINORS` in src/start_dev.rs: the 1.x minors whose
//! output the port follows) and oj's own route code splitter
//! (`oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS`). The Start tests take
//! both for granted; an `npm ci` bump of a fixture past a gate would quietly
//! hand them the package's generator or splitter instead, and a refresh of
//! the parity copy past one would check a port against a version its gate
//! does not admit. `oj` is a binary crate, so the generator's gate is read
//! off the source line that declares it.
//!
//! Without a fixture installed its check skips, unless `OJ_REQUIRE_FIXTURES`.
//! The canary fixture (`OJ_TANSTACK_CANARY_FIXTURE`, see tanstack_canary) has
//! its versions read against both gates and the verdict printed.

mod tanstack_canary;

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

/// The installed @tanstack/router-plugin of a fixture app: the copy Start's
/// chain resolves, which is the one the gate reads. None without the
/// install; a fixture installed whose chain reaches no router-plugin is a
/// failure, not a skip.
fn installed_router_plugin(fixture: &str) -> Option<String> {
    let root = crate_dir().join(format!("../../e2e/fixtures/{fixture}"));
    if !root.join("node_modules/@tanstack/react-start").is_dir() {
        return None;
    }
    Some(
        oj_server::plugins::installed_router_plugin_version(&root)
            .unwrap_or_else(|| panic!("{fixture}: no @tanstack/router-plugin down Start's chain")),
    )
}

#[test]
fn the_fixtures_router_plugins_are_inside_the_native_split_gate() {
    let gate = oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS;
    assert!(gate.start() <= gate.end(), "the gate {gate:?} is empty");
    let mut checked = Vec::new();
    for fixture in ["start-app", "start-config-package", "start-stylex-app"] {
        let Some(version) = installed_router_plugin(fixture) else {
            assert!(
                std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
                "OJ_REQUIRE_FIXTURES is set but the {fixture} fixture is not installed"
            );
            eprintln!("skipping {fixture}: npm ci --prefix e2e/fixtures/{fixture}");
            continue;
        };
        assert!(
            oj_server::plugins::native_route_split_version(&version),
            "e2e/fixtures/{fixture} installs @tanstack/router-plugin {version}, outside the \
             1.{}.{}..=1.{} gate of oj's route code splitter (NATIVE_ROUTE_SPLIT_MINORS and \
             NATIVE_ROUTE_SPLIT_FIRST_PATCH in crates/oj_server/src/plugins/route_split_gate.rs): \
             the Start tests would run Start's splitter on the plugin host instead; check the \
             port against that version and raise the gate, or pin the fixture back",
            gate.start(),
            oj_server::plugins::NATIVE_ROUTE_SPLIT_FIRST_PATCH,
            gate.end()
        );
        checked.push((fixture, version));
    }
    eprintln!("checked: {checked:?}");

    // The splitter's parity tests (oj_compiler's route_split::ported_tests)
    // run on the same copy as the generator's: its version is what the
    // upper bound was checked against.
    let copy = std::fs::read_to_string(
        crate_dir().join("../../e2e/fixtures/tanstack-router-tests/VERSION"),
    )
    .unwrap();
    let (major, minor) = major_minor(copy.trim().trim_start_matches('v'));
    assert!(
        major == 1 && gate.contains(&minor),
        "e2e/fixtures/tanstack-router-tests is the copy of {} but oj's route code splitter \
         is gated to 1.{}..=1.{} (NATIVE_ROUTE_SPLIT_MINORS): once the ported tests pass on \
         the copy, raise the gate to it",
        copy.trim(),
        gate.start(),
        gate.end()
    );
}

/// The canary fixture's versions against both gates, printed for the job
/// that watches the latest release: whether oj's generator and splitter
/// would run for an app on it, or the package's would. A gate the version
/// falls outside of is the job's finding, not a failure; a manifest that
/// cannot be read is.
#[test]
fn the_canary_fixtures_versions_are_read_against_both_gates() {
    let Some(root) = tanstack_canary::fixture() else {
        return;
    };
    let versions = tanstack_canary::versions(&root);
    // The generator's gate reads the hoisted copy first, then the chain's
    // (start_dev's `installed_router_generator_version`).
    let generator = tanstack_canary::package_dir(&root, "@tanstack/router-generator")
        .and_then(|dir| tanstack_canary::version_of(&dir))
        .or_else(|| Some(versions.router_generator.clone()).filter(|v| v != "?"));
    let plugin = oj_server::plugins::installed_router_plugin_version(&root);
    let tree_gate = gate();
    let split_gate = oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS;
    let verdict = |admits: bool| if admits { "admits" } else { "does not admit" };
    let tree = generator.as_deref().map(|v| {
        let (major, minor) = major_minor(v);
        verdict(major == 1 && tree_gate.contains(&minor))
    });
    let split = plugin
        .as_deref()
        .map(|v| verdict(oj_server::plugins::native_route_split_version(v)));
    eprintln!(
        "canary: {versions}: the route tree gate (1.{}..=1.{}) {} router-generator {}; the \
         route split gate (1.{}.{}..=1.{}) {} router-plugin {}",
        tree_gate.start(),
        tree_gate.end(),
        tree.unwrap_or("cannot read"),
        generator.as_deref().unwrap_or("?"),
        split_gate.start(),
        oj_server::plugins::NATIVE_ROUTE_SPLIT_FIRST_PATCH,
        split_gate.end(),
        split.unwrap_or("cannot read"),
        plugin.as_deref().unwrap_or("?")
    );
    assert!(
        generator.is_some(),
        "no @tanstack/router-generator manifest readable under {}",
        root.display()
    );
    assert!(
        plugin.is_some(),
        "no @tanstack/router-plugin manifest readable down Start's chain under {}",
        root.display()
    );
}
