// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use super::upstream_url;

fn origin() -> reqwest::Url {
    reqwest::Url::parse("https://id-preview--p.example.test").unwrap()
}

fn upstream(path_and_query: &str, token: Option<&str>) -> Option<String> {
    upstream_url(&origin(), path_and_query, token).map(|u| u.to_string())
}

#[test]
fn the_asset_route_is_forwarded_with_its_query_and_the_token() {
    assert_eq!(
        upstream("/__l5e/assets-v1/abc/logo.webp?width=64", Some("tok")).as_deref(),
        Some("https://id-preview--p.example.test/__l5e/assets-v1/abc/logo.webp?width=64&__lovable_token=tok")
    );
    assert_eq!(
        upstream("/__l5e/assets-v1/abc/logo.webp", None).as_deref(),
        Some("https://id-preview--p.example.test/__l5e/assets-v1/abc/logo.webp")
    );
}

#[test]
fn a_path_that_resolves_off_the_route_is_not_forwarded() {
    // Resolved first: these would carry the token to another route.
    assert_eq!(upstream("/__l5e/assets-v1/../secret", Some("tok")), None);
    assert_eq!(upstream("/__l5e/assets-v1/abc/../../x", Some("tok")), None);
    // A deeper or shallower path is not the route either.
    assert_eq!(upstream("/__l5e/assets-v1/abc/dir/file", Some("tok")), None);
    assert_eq!(upstream("/__l5e/assets-v1/abc", Some("tok")), None);
    assert_eq!(upstream("/__l5e/assets-v1/abc/", Some("tok")), None);
}

#[test]
fn the_token_is_escaped_as_a_query_value() {
    let url = upstream("/__l5e/assets-v1/abc/a.png", Some("a b&c=d")).unwrap();
    assert!(url.ends_with("?__lovable_token=a+b%26c%3Dd"), "{url}");
}

#[test]
fn an_encoded_dot_segment_resolves_off_the_route_too() {
    assert_eq!(
        upstream("/__l5e/assets-v1/%2e%2e/documents/secrets.pdf", Some("tok")),
        None
    );
    assert_eq!(
        upstream("/__l5e/assets-v1/abc/%2e%2e/%2e%2e/x", Some("tok")),
        None
    );
    assert_eq!(upstream("/__l5e/assets-v1/abc/.%2e/x", Some("tok")), None);
    // A query value is not a path: forwarded as written.
    assert_eq!(
        upstream("/__l5e/assets-v1/abc/x.png?next=/../", None).as_deref(),
        Some("https://id-preview--p.example.test/__l5e/assets-v1/abc/x.png?next=/../")
    );
}

// `URLSearchParams.set`: a token the page's URL carried is replaced where
// it stood, any other dropped, the other parameters kept in their order.
#[test]
fn a_token_the_url_carried_is_replaced_by_the_sandbox_s() {
    assert_eq!(
        upstream(
            "/__l5e/assets-v1/abc/x.png?__lovable_token=old&w=1",
            Some("tok")
        )
        .as_deref(),
        Some(
            "https://id-preview--p.example.test/__l5e/assets-v1/abc/x.png?__lovable_token=tok&w=1"
        )
    );
    assert_eq!(
        upstream(
            "/__l5e/assets-v1/abc/x.png?w=1&__lovable_token=old&h=2&__lovable_token=older",
            Some("tok")
        )
        .as_deref(),
        Some(
            "https://id-preview--p.example.test/__l5e/assets-v1/abc/x.png?w=1&__lovable_token=tok&h=2"
        )
    );
    // Without a token of its own the forward sends the URL as it came.
    assert_eq!(
        upstream("/__l5e/assets-v1/abc/x.png?__lovable_token=old", None).as_deref(),
        Some("https://id-preview--p.example.test/__l5e/assets-v1/abc/x.png?__lovable_token=old")
    );
}

// An origin's port is kept; a path or query it carries is not the route's.
#[test]
fn the_origin_s_path_and_query_give_way_to_the_asset_s() {
    let origin = reqwest::Url::parse("https://h:8443/base/?q=1").unwrap();
    assert_eq!(
        upstream_url(&origin, "/__l5e/assets-v1/a/b", None)
            .unwrap()
            .to_string(),
        "https://h:8443/__l5e/assets-v1/a/b"
    );
}

// Only an http(s) URL with a host is an origin; anything else forwards
// nothing (and says so on stderr).
#[test]
fn the_knobs_give_an_origin_only_for_an_http_url() {
    let with = |origin: &str| {
        super::PreviewAssets::from_knobs(&oj_env::Knobs {
            assets_origin: Some(origin.into()),
            assets_token: Some("tok".into()),
            ..Default::default()
        })
    };
    for bad in [
        "p.lovable.app",
        "localhost:8080",
        "ftp://h",
        "https://",
        "not a url",
    ] {
        assert!(with(bad).is_none(), "{bad}");
    }
    let assets = with("https://h/base/?q=1").unwrap();
    assert_eq!(assets.origin.as_str(), "https://h/base/?q=1");
    assert_eq!(assets.token.as_deref(), Some("tok"));
    assert_eq!(assets.idle_timeout, super::IDLE_TIMEOUT);
    assert!(with("http://127.0.0.1:9").is_some());
    assert!(super::PreviewAssets::from_knobs(&oj_env::Knobs::default()).is_none());
}

// The query goes as `URLSearchParams` serialized it with a token (the
// plugin's `parsed.search` after `set`), and as written without one; a
// bare `?` is no query either way.
#[test]
fn the_query_is_serialized_as_the_plugin_s_was() {
    let base = "https://id-preview--p.example.test/__l5e/assets-v1/abc/x.png";
    for (written, with_token) in [
        ("w=64", "w=64&__lovable_token=tok"),
        ("a=1%20b", "a=1+b&__lovable_token=tok"),
        ("a=1+b", "a=1+b&__lovable_token=tok"),
        ("a=%2B%26%3D", "a=%2B%26%3D&__lovable_token=tok"),
        ("x=", "x=&__lovable_token=tok"),
        ("x", "x=&__lovable_token=tok"),
        ("b=2&a=1&b=3", "b=2&a=1&b=3&__lovable_token=tok"),
        ("n=%C3%A9", "n=%C3%A9&__lovable_token=tok"),
        ("n=\u{e9}", "n=%C3%A9&__lovable_token=tok"),
        ("s=a;b", "s=a%3Bb&__lovable_token=tok"),
        ("p=100%25", "p=100%25&__lovable_token=tok"),
        ("q='\"<>[]", "q=%27%22%3C%3E%5B%5D&__lovable_token=tok"),
        ("q=~!*()", "q=%7E%21*%28%29&__lovable_token=tok"),
    ] {
        let path = format!("/__l5e/assets-v1/abc/x.png?{written}");
        assert_eq!(
            upstream(&path, Some("tok")).as_deref(),
            Some(format!("{base}?{with_token}").as_str()),
            "{written} with a token"
        );
        let verbatim = reqwest::Url::parse(&format!("http://x{path}"))
            .unwrap()
            .query()
            .unwrap()
            .to_string();
        assert_eq!(
            upstream(&path, None).as_deref(),
            Some(format!("{base}?{verbatim}").as_str()),
            "{written} without a token"
        );
    }
    assert_eq!(
        upstream("/__l5e/assets-v1/abc/x.png?", None).as_deref(),
        Some(base)
    );
    assert_eq!(
        upstream("/__l5e/assets-v1/abc/x.png?", Some("tok")).as_deref(),
        Some(format!("{base}?__lovable_token=tok").as_str())
    );
}
