// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Start's absolute-file URLs obey the base dev server's filesystem policy
//! before either the raw asset reader or the CSS pipeline runs.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use start_app::{app, App, Server};

const SECRET: &str = "oj-fs-policy-secret-marker";

fn write(root: &Path, name: &str, body: &str) {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

// The ancestor node_modules used to make all of this parent readable through
// Start, even though only the dependency directory is allowed by /@fs.
fn fixture(name: &str, fs: Option<serde_json::Value>) -> Option<(tempfile::TempDir, App)> {
    let mut app = app(name)?;
    let parent = tempfile::tempdir().unwrap();
    let parent_path = parent.path().canonicalize().unwrap();
    let root = parent_path.join("web");
    std::fs::rename(&app.0, &root).unwrap();
    app.0 = root;
    write(
        &parent_path,
        "node_modules/policy-dep/asset.txt",
        "dependency asset",
    );
    write(&parent_path, "outside.txt", SECRET);
    write(&parent_path, "shared/asset.txt", "shared asset");
    write(&parent_path, "shared/.env", SECRET);
    for name in [
        "security/.env",
        "security/.env.local",
        "security/server.pem",
        "security/server.crt",
        "security/.git/config",
        "security/private/token.txt",
        "security/signing.key",
        "security/theme.private.css",
    ] {
        write(&app.0, name, SECRET);
    }
    write(&app.0, "security/plain.txt", "ordinary asset");
    write(&app.0, "security/plain.css", ".policy-ok { color: red; }\n");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            app.0.join("security/.env"),
            app.0.join("security/alias.txt"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            parent_path.join("outside.txt"),
            app.0.join("security/escape.txt"),
        )
        .unwrap();
    }
    let config = app.0.join("vite.config.ts");
    let source = std::fs::read_to_string(&config).unwrap();
    let options = match fs {
        Some(fs) => format!("base: '/app/', server: {{ fs: {fs} }},"),
        None => "base: '/app/',".to_string(),
    };
    let patched = source.replacen(
        "export default defineConfig({",
        &format!("export default defineConfig({{\n  {options}"),
        1,
    );
    assert_ne!(patched, source, "the fixture config moved");
    std::fs::write(config, patched).unwrap();
    Some((parent, app))
}

fn url(file: &Path) -> String {
    format!("/@oj-start/fs{}", file.display())
}

fn expect(dev: &Server, path: &str, status: u16, body: Option<&str>) {
    let (got, text) = dev.request("GET", path, &[]);
    assert_eq!(got, status, "GET {path}: {text}\n{}", dev.output());
    if status == 403 {
        assert!(!text.contains(SECRET), "GET {path} leaked its body");
    }
    if let Some(body) = body {
        assert!(text.contains(body), "GET {path}: {text}");
    }
}

fn defaults_denied(dev: &Server, root: &Path) {
    for name in [
        "security/.env",
        "security/.env.local",
        "security/server.pem",
        "security/server.crt",
        "security/.git/config",
    ] {
        let path = url(&root.join(name));
        expect(dev, &path, 403, None);
        expect(dev, &format!("/app{path}?import"), 403, None);
    }
    let encoded = url(&root.join("security/.env")).replace("/.env", "/%2eenv");
    expect(dev, &encoded, 403, None);
    #[cfg(unix)]
    expect(dev, &url(&root.join("security/alias.txt")), 403, None);
}

#[test]
fn start_fs_defaults_and_ancestor_node_modules_are_contained() {
    let Some((parent_dir, app)) = fixture("fs-defaults", None) else {
        return;
    };
    let parent = parent_dir.path().canonicalize().unwrap();
    let dev = Server::oj_dev(&app.0);
    defaults_denied(&dev, &app.0);
    let ordinary = url(&app.0.join("security/plain.txt"));
    expect(&dev, &ordinary, 200, Some("ordinary asset"));
    expect(&dev, &format!("/app{ordinary}"), 200, Some("ordinary asset"));
    expect(
        &dev,
        &url(&app.0.join("security/plain.css")),
        200,
        Some("policy-ok"),
    );
    expect(
        &dev,
        &url(&parent.join("node_modules/policy-dep/asset.txt")),
        200,
        Some("dependency asset"),
    );
    expect(&dev, &url(&parent.join("outside.txt")), 403, None);
    expect(&dev, &url(&app.0.join("../outside.txt")), 403, None);
    #[cfg(unix)]
    expect(&dev, &url(&app.0.join("security/escape.txt")), 403, None);
    expect(&dev, &url(&app.0.join("security/missing.txt")), 404, None);

    // The existing outer gates still apply to a route-hook asset.
    let (status, _) = dev.request("GET", &ordinary, &[("Host", "foreign.invalid".into())]);
    assert_eq!(status, 403);
    for (origin, reflected) in [
        ("http://foreign.invalid", false),
        ("http://localhost:1234", true),
    ] {
        let (status, headers, _) = dev.fetch("GET", &ordinary, &[("Origin", origin.into())]);
        assert_eq!(status, 200);
        assert_eq!(
            headers
                .iter()
                .any(|(k, v)| k == "access-control-allow-origin" && v == origin),
            reflected
        );
    }
}

#[test]
fn start_fs_honors_custom_allow_and_deny() {
    let fs = serde_json::json!({
        "allow": [".", "../shared"],
        "deny": ["security/private/**", "*.key", "*.private.css"]
    });
    let Some((parent_dir, app)) = fixture("fs-configured", Some(fs)) else {
        return;
    };
    let parent = parent_dir.path().canonicalize().unwrap();
    let dev = Server::oj_dev(&app.0);
    defaults_denied(&dev, &app.0);
    for name in [
        "security/private/token.txt",
        "security/signing.key",
        "security/theme.private.css",
    ] {
        expect(&dev, &url(&app.0.join(name)), 403, None);
    }
    // Existing files cannot be read through the virtual stylesheet route.
    expect(
        &dev,
        &format!(
            "/@oj-start/id/{}",
            app.0.join("security/theme.private.css").display()
        ),
        403,
        None,
    );
    expect(
        &dev,
        &url(&parent.join("shared/asset.txt")),
        200,
        Some("shared asset"),
    );
    expect(&dev, &url(&parent.join("shared/.env")), 403, None);
    expect(&dev, &url(&parent.join("outside.txt")), 403, None);
    expect(
        &dev,
        &url(&app.0.join("security/plain.txt")),
        200,
        Some("ordinary asset"),
    );
}

#[test]
fn start_fs_strict_false_still_enforces_deny() {
    let fs = serde_json::json!({"strict": false, "allow": [], "deny": ["*.key", "*.private.css"]});
    let Some((parent_dir, app)) = fixture("fs-nonstrict", Some(fs)) else {
        return;
    };
    let parent = parent_dir.path().canonicalize().unwrap();
    let dev = Server::oj_dev(&app.0);
    defaults_denied(&dev, &app.0);
    expect(&dev, &url(&parent.join("outside.txt")), 200, Some(SECRET));
    expect(&dev, &url(&app.0.join("security/signing.key")), 403, None);
    expect(
        &dev,
        &url(&app.0.join("security/theme.private.css")),
        403,
        None,
    );
    expect(
        &dev,
        &url(&app.0.join("security/plain.css")),
        200,
        Some("policy-ok"),
    );
}
