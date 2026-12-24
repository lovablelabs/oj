use super::*;
use axum::http::Request;
use tower::ServiceExt;

fn router(dir: &Path, base: &str, spa: bool) -> Router {
    preview_router(&PreviewOptions {
        dir: dir.to_path_buf(),
        base: base.to_string(),
        spa_fallback: spa,
        headers: vec![("x-preview-test".into(), "yes".into())],
        ..Default::default()
    })
    .unwrap()
    .0
}

async fn request(app: &Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::HOST, "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

fn encoded_absolute(path: &Path) -> String {
    path.to_str()
        .unwrap()
        .replace('%', "%25")
        .replace('\\', "%5C")
        .replace('/', "%2F")
        .replace(':', "%3A")
}

#[tokio::test]
async fn preview_router_rejects_absolute_and_parent_paths() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("dist");
    let outside = temp.path().join("dist-private");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(outside.join("page")).unwrap();
    std::fs::write(dir.join("index.html"), "root").unwrap();
    for name in ["secret.txt", "noext", "page/index.html", "sibling.html"] {
        std::fs::write(outside.join(name), "SECRET-OUTSIDE").unwrap();
    }

    let mut attacks: Vec<String> = [
        "%2Fetc/passwd",
        "%2f%2fserver/share/file.txt",
        "%5CWindows%5Cwin.ini",
        "C%3A/Windows/win.ini",
        "C%3AWindows/win.ini",
        "./C%3A/Windows/win.ini",
        "%5C%5Cserver%5Cshare%5Cfile.txt",
        "%5C%5C%3F%5CC%3A%5CWindows%5Cwin.ini",
        "%5C%5C.%5CC%3A%5CWindows%5Cwin.ini",
        "../secret.txt",
        "%2e%2e/secret.txt",
        "a%2F..%2F..%2Fsecret.txt",
        "a%5C..%5C..%5Csecret.txt",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    // The same absolute-path attack reaches direct reads, directory-index
    // fallback and sibling-HTML fallback, on both Unix and Windows.
    for name in ["secret.txt", "noext", "page", "sibling"] {
        attacks.push(encoded_absolute(&outside.join(name)));
    }
    for base in ["/", "/app/"] {
        for spa in [false, true] {
            let app = router(&dir, base, spa);
            for attack in &attacks {
                let uri = format!("{base}{attack}");
                let (status, _, body) = request(&app, &uri).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
                assert!(!body.contains("SECRET-OUTSIDE"), "{uri}");
            }
        }
    }
}

#[tokio::test]
async fn preview_router_preserves_encoded_names_and_html_fallbacks() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    for (name, body) in [
        ("index.html", "root"),
        ("Cool Asset.txt", "space"),
        ("café.txt", "unicode"),
        ("100%.txt", "percent"),
        ("%2F.txt", "encoded-percent"),
        ("a..b.txt", "dots"),
        ("nested/index.html", "nested"),
        ("nested.html", "shadowed"),
        ("about.html", "about"),
        ("assets/app.js", "javascript"),
    ] {
        std::fs::write(dir.join(name), body).unwrap();
    }
    for base in ["/", "/app/"] {
        for spa in [false, true] {
            let app = router(dir, base, spa);
            for (path, expected) in [
                ("", "root"),
                ("Cool%20Asset.txt", "space"),
                ("caf%C3%A9.txt", "unicode"),
                ("100%25.txt", "percent"),
                ("%252F.txt", "encoded-percent"),
                ("a..b.txt", "dots"),
                ("nested%2Findex.html", "nested"),
                ("nested", "nested"),
                ("nested/", "nested"),
                ("about", "about"),
                ("assets/app.js", "javascript"),
            ] {
                let uri = format!("{base}{path}");
                let (status, headers, body) = request(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(body, expected, "{uri}");
                assert_eq!(headers["x-preview-test"], "yes");
                if expected == "javascript" {
                    assert_eq!(headers[header::CONTENT_TYPE], "text/javascript");
                    assert_eq!(
                        headers[header::CACHE_CONTROL],
                        "public, max-age=31536000, immutable"
                    );
                } else if matches!(expected, "root" | "nested" | "about") {
                    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
                    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
                }
            }
            let (status, _, body) = request(&app, &format!("{base}missing/route")).await;
            if spa {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body, "root");
            } else {
                assert_eq!(status, StatusCode::NOT_FOUND);
            }
            assert_eq!(
                request(&app, &format!("{base}missing.txt")).await.0,
                StatusCode::NOT_FOUND
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn preview_router_confines_symlinks_in_every_selection() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("dist");
    // Shares a string prefix with dist, but is not a descendant component.
    let outside = temp.path().join("dist-private");
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(dir.join("index.html"), "root").unwrap();
    std::fs::write(dir.join("safe.txt"), "safe").unwrap();
    std::fs::write(outside.join("secret.txt"), "SECRET-OUTSIDE").unwrap();
    std::fs::write(outside.join("index.html"), "SECRET-OUTSIDE").unwrap();
    symlink(outside.join("secret.txt"), dir.join("leak.txt")).unwrap();
    symlink(outside.join("secret.txt"), dir.join("noext")).unwrap();
    symlink(&outside, dir.join("page")).unwrap();
    symlink(outside.join("index.html"), dir.join("sibling.html")).unwrap();
    symlink(outside.join("index.html"), dir.join("nested/index.html")).unwrap();
    symlink(dir.join("safe.txt"), dir.join("safe-link.txt")).unwrap();
    symlink(dir.join("index.html"), dir.join("safe-page.html")).unwrap();

    for spa in [false, true] {
        let app = router(&dir, "/", spa);
        for uri in ["/leak.txt", "/noext", "/page", "/page/", "/sibling", "/nested"] {
            let (status, _, body) = request(&app, uri).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert!(!body.contains("SECRET-OUTSIDE"), "{uri}");
        }
        for (uri, expected) in [("/safe-link.txt", "safe"), ("/safe-page", "root")] {
            let (status, _, body) = request(&app, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(body, expected);
        }
    }

    std::fs::remove_file(dir.join("index.html")).unwrap();
    symlink(outside.join("index.html"), dir.join("index.html")).unwrap();
    let app = router(&dir, "/", true);
    for uri in ["/", "/index.html", "/missing/route"] {
        let (status, _, body) = request(&app, uri).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert!(!body.contains("SECRET-OUTSIDE"), "{uri}");
    }
}
