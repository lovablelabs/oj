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
