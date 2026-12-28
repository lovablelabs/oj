// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The HTTP resolver is an unrestricted capability, not a file-serving API.
//! Its credential must be checked before any filesystem or plugin resolution.

use axum::body::Body;
use axum::http::Request;
use oj_server::SsrResolution;

use crate::{App, INDEX_HTML};

const DENIED: &str = "oj: SSR resolution requires authorization";

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn url(prefix: &str, importer: &std::path::Path, spec: &str) -> String {
    format!(
        "{prefix}/@ssr-resolve?importer={}&spec={}",
        encode(&importer.to_string_lossy()),
        encode(spec)
    )
}

async fn denied(server: &crate::Server, url: &str, credential: Option<&str>) {
    let mut request = Request::get(url);
    if let Some(credential) = credential {
        request = request.header("authorization", credential);
    }
    let response = server
        .request(request.body(Body::empty()).unwrap())
        .await;
    assert_eq!(response.status, 403, "{url}: {}", response.body);
    assert_eq!(response.body, DENIED, "{url}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unrestricted_resolution_requires_a_server_only_credential() {
    let outside = App::new(&[
        ("entry.js", "export {};\n"),
        ("present.js", "export const secret = 1;\n"),
    ]);
    let app = App::new(&[
        ("package.json", r#"{"name":"ssr-auth","private":true,"type":"module"}"#),
        ("oj.config.json", r#"{"base":"/app/","server":{"cors":true}}"#),
        ("index.html", INDEX_HTML),
        ("src/main.js", "export {};\n"),
        (".env", "SECRET=private\n"),
    ]);
    let outside_id = std::fs::canonicalize(outside.root.join("present.js"))
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let plugins = format!(
        r#"let calls = 0;
export default [{{
  name: "ssr-auth-probe",
  resolveId(id) {{
    if (id === "virtual:ssr-private-count") return "\0ssr-private-count:" + calls;
    if (id === "virtual:ssr-private-path") {{ calls++; return {outside}; }}
    if (id === "./ssr-private-error") {{ calls++; throw new Error({outside}); }}
    return null;
  }},
}}];
"#,
        outside = serde_json::to_string(&outside_id).unwrap(),
    );
    app.write(&[("oj.plugins.mjs", &plugins)]);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside.root, app.root.join("outside-link")).unwrap();

    let server = app.serve().await;
    let main = app.root.join("src/main.js");
    let foreign = outside.root.join("entry.js");
    let token = server.built.ssr.http_resolve_token();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    for public in ["/app/@oj/client.js", "/app/@vite/client", "/app/"] {
        assert!(!server.text(public).await.contains(token), "{public}");
    }

    // The same response for real/missing files, denied files, traversal,
    // file URLs, plugin IDs and plugin diagnostics. Neither base spelling,
    // a permissive CORS policy, nor a query-string token bypasses the gate.
    let cases = [
        (&foreign, "./present.js".to_string()),
        (&foreign, "./missing.js".to_string()),
        (
            &main,
            format!(
                "../../{}/present.js",
                outside.root.file_name().unwrap().to_string_lossy()
            ),
        ),
        (&main, "../.env".to_string()),
        (&main, format!("file://{outside_id}")),
        (&main, "../outside-link/present.js".to_string()),
        (&main, "virtual:ssr-private-path".to_string()),
        (&main, "./ssr-private-error".to_string()),
    ];
    for prefix in ["", "/app"] {
        for (importer, spec) in &cases {
            let url = url(prefix, importer, spec);
            denied(&server, &url, None).await;
            denied(&server, &url, Some("Bearer wrong")).await;
        }
        denied(&server, &format!("{prefix}/@ssr-resolve"), None).await;
        denied(
            &server,
            &format!("{}&token={token}", url(prefix, &foreign, "./present.js")),
            None,
        )
        .await;
        let response = server
            .request(
                Request::head(url(prefix, &foreign, "./present.js"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status, 403);
    }
    assert_eq!(
        server
            .built
            .ssr
            .resolve(main.to_str().unwrap(), "virtual:ssr-private-count")
            .await
            .unwrap(),
        SsrResolution::Module("\0ssr-private-count:0".to_string()),
        "anonymous requests must not run resolveId",
    );

    // Trusted in-process callers still resolve outside the project, including
    // canonical symlink targets. The authenticated HTTP contract is unchanged.
    assert_eq!(
        server
            .built
            .ssr
            .resolve(foreign.to_str().unwrap(), "./present.js")
            .await
            .unwrap(),
        SsrResolution::Module(outside_id.clone()),
    );
    #[cfg(unix)]
    assert_eq!(
        server
            .built
            .ssr
            .resolve(main.to_str().unwrap(), "../outside-link/present.js")
            .await
            .unwrap(),
        SsrResolution::Module(outside_id.clone()),
    );
    let authorization = format!("Bearer {token}");
    for prefix in ["", "/app"] {
        let response = server
            .request(
                Request::get(url(prefix, &foreign, "./present.js"))
                    .header("authorization", &authorization)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status, 200, "{}", response.body);
        let body: serde_json::Value = serde_json::from_str(&response.body).unwrap();
        assert_eq!(body, serde_json::json!({"id": outside_id}));
    }
    assert_eq!(
        server
            .built
            .ssr
            .resolve(main.to_str().unwrap(), "virtual:ssr-private-path")
            .await
            .unwrap(),
        SsrResolution::Module(outside_id),
    );
    let error = server
        .built
        .ssr
        .resolve(main.to_str().unwrap(), "./ssr-private-error")
        .await
        .unwrap_err();
    assert!(error.contains("present.js"), "{error}");
}
