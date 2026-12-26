use super::*;

fn opts(json: &str) -> oj_config::ProxyOptions {
    serde_json::from_str(json).unwrap()
}

/// A route for an entry's JSON, on the context `/`.
fn route(json: &str) -> ProxyRoute {
    ProxyRoute::new("/".into(), serde_json::from_str(json).unwrap())
}

fn reply(status: u16, location: &str, cookies: &[&str]) -> (u16, HeaderMap) {
    let mut headers = HeaderMap::new();
    headers.insert(header::LOCATION, location.parse().unwrap());
    for c in cookies {
        headers.append(header::SET_COOKIE, c.parse().unwrap());
    }
    (status, headers)
}

fn cookies(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect()
}

// http-proxy-3 setRedirectHostRewrite: only a redirect (201/301/302/307/308)
// whose Location is on the target's host moves, and only when asked.
#[test]
fn location_rewrites_follow_http_proxy() {
    let auto = opts(r#"{"target":"http://127.0.0.1:9000","autoRewrite":true}"#);
    let (status, mut h) = reply(302, "http://127.0.0.1:9000/next?x=1", &[]);
    rewrite_reply_headers(&auto, Some("localhost:5173"), status, &mut h);
    assert_eq!(h[header::LOCATION], "http://localhost:5173/next?x=1");

    let host = opts(
        r#"{"target":"http://127.0.0.1:9000","hostRewrite":"app.test","protocolRewrite":"https"}"#,
    );
    let (status, mut h) = reply(307, "http://127.0.0.1:9000/next", &[]);
    rewrite_reply_headers(&host, Some("localhost:5173"), status, &mut h);
    // The host setter keeps the old port when the value names none.
    assert_eq!(h[header::LOCATION], "https://app.test:9000/next");

    for (status, location) in [
        (302, "http://elsewhere.test/next"), // another host
        (302, "/next"),                      // relative
        (303, "http://127.0.0.1:9000/next"), // 303 is not in redirectRegex
        (200, "http://127.0.0.1:9000/next"),
    ] {
        let (status, mut h) = reply(status, location, &[]);
        rewrite_reply_headers(&auto, Some("localhost:5173"), status, &mut h);
        assert_eq!(h[header::LOCATION], location, "{status} {location}");
    }

    // Without an option nothing moves.
    let plain = opts(r#"{"target":"http://127.0.0.1:9000"}"#);
    let (status, mut h) = reply(302, "http://127.0.0.1:9000/next", &["a=1; Domain=x.test"]);
    rewrite_reply_headers(&plain, Some("localhost:5173"), status, &mut h);
    assert_eq!(h[header::LOCATION], "http://127.0.0.1:9000/next");
    assert_eq!(cookies(&h), ["a=1; Domain=x.test"]);
}

// http-proxy-3 rewriteCookieProperty, on every Set-Cookie.
#[test]
fn cookie_rewrites_follow_http_proxy() {
    let all = opts(
        r#"{"target":"http://t","cookieDomainRewrite":"localhost","cookiePathRewrite":{"/api":"/","/keep":"/keep"}}"#,
    );
    let (status, mut h) = reply(
        200,
        "/",
        &[
            "a=1; Domain=backend.test; Path=/api; HttpOnly",
            "b=2; path=/other",
            "c=3",
        ],
    );
    rewrite_reply_headers(&all, None, status, &mut h);
    assert_eq!(
        cookies(&h),
        [
            "a=1; Domain=localhost; Path=/; HttpOnly",
            "b=2; path=/other",
            "c=3"
        ]
    );

    // A map entry (or "*") with an empty value removes the attribute.
    let remove =
        opts(r#"{"target":"http://t","cookieDomainRewrite":{"backend.test":"","*":"kept.test"}}"#);
    let (status, mut h) = reply(
        200,
        "/",
        &["a=1; Domain=backend.test; Path=/", "b=2; domain=other.test"],
    );
    rewrite_reply_headers(&remove, None, status, &mut h);
    assert_eq!(cookies(&h), ["a=1; Path=/", "b=2; domain=kept.test"]);

    let off = opts(r#"{"target":"http://t","cookieDomainRewrite":false}"#);
    let (status, mut h) = reply(200, "/", &["a=1; Domain=backend.test"]);
    rewrite_reply_headers(&off, None, status, &mut h);
    assert_eq!(cookies(&h), ["a=1; Domain=backend.test"]);
}

// Vite: a string entry is `{ target, changeOrigin: true }`.
#[test]
fn string_entries_change_origin_like_vite() {
    let entries: std::collections::BTreeMap<String, oj_config::ProxyEntry> = serde_json::from_str(
        r#"{"/a":"http://t","/b":{"target":"http://t"},"/c":{"target":"http://t","changeOrigin":true}}"#,
    )
    .unwrap();
    assert!(entries["/a"].change_origin());
    assert!(!entries["/b"].change_origin());
    assert!(entries["/c"].change_origin());
}

/// An upstream for the redirect rules: `/r/<status>` redirects to
/// `/echo` on `next_host`; `/echo` answers with the method, body and cookie
/// it received.
async fn redirect_server(next_host: fn(u16) -> String) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new()
        .route(
            "/r/{status}",
            axum::routing::any(
                move |axum::extract::Path(status): axum::extract::Path<u16>| async move {
                    Response::builder()
                        .status(status)
                        .header(header::LOCATION, format!("http://{}/echo", next_host(port)))
                        .body(Body::empty())
                        .unwrap()
                },
            ),
        )
        .route(
            "/loop",
            axum::routing::any(|| async {
                Response::builder()
                    .status(302)
                    .header(header::LOCATION, "/loop")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/echo",
            axum::routing::any(
                |method: Method, headers: HeaderMap, body: String| async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("-")
                        .to_string();
                    format!("{method} {body} {cookie}")
                },
            ),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

async fn follow(port: u16, method: Method, path: &str) -> Result<(u16, String), String> {
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, "sid=1".parse().unwrap());
    headers.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
    let resp = follow_redirects(
        &plugin_mw::browser_hop_client(false),
        method,
        &format!("http://127.0.0.1:{port}{path}"),
        headers,
        axum::body::Bytes::from_static(b"payload"),
    )
    .await?;
    Ok((resp.status().as_u16(), resp.text().await.unwrap()))
}

// follow-redirects' rules, which http-proxy's `followRedirects` uses.
#[tokio::test]
async fn follow_redirects_keeps_follow_redirects_rules() {
    let port = redirect_server(|port| format!("127.0.0.1:{port}")).await;
    // 307/308 replay the method and the body; 301/302 keep a PUT.
    for (method, status, want) in [
        (Method::POST, 307, "POST payload sid=1"),
        (Method::PUT, 308, "PUT payload sid=1"),
        (Method::PUT, 302, "PUT payload sid=1"),
        // A POST answered with 301/302, and anything answered with 303,
        // continues as a body-less GET.
        (Method::POST, 302, "GET  sid=1"),
        (Method::DELETE, 303, "GET  sid=1"),
    ] {
        let got = follow(port, method.clone(), &format!("/r/{status}"))
            .await
            .unwrap();
        assert_eq!(got, (200, want.to_string()), "{method} {status}");
    }
    assert_eq!(
        follow(port, Method::GET, "/loop").await.unwrap_err(),
        "Maximum number of redirects exceeded"
    );

    // Leaving the host drops the cookie (the body stays: the method did not
    // change).
    let port = redirect_server(|port| format!("localhost:{port}")).await;
    assert_eq!(
        follow(port, Method::GET, "/r/302").await.unwrap(),
        (200, "GET payload -".to_string())
    );
}

// http-proxy-3's XHeaders, from the browser's connection.
#[tokio::test]
async fn forwarded_headers_follow_http_proxy() {
    let conn = crate::tls::ClientConn {
        addr: "203.0.113.7:5555".parse().unwrap(),
        encrypted: true,
    };
    let mut h = HeaderMap::new();
    h.insert(header::HOST, "localhost:8443".parse().unwrap());
    h.append("x-forwarded-for", "10.0.0.1".parse().unwrap());
    h.append("x-forwarded-for", "10.0.0.2".parse().unwrap());
    crate::tls::with_client_conn(conn, async { add_forwarded_headers(&mut h, false) }).await;
    assert_eq!(h["x-forwarded-for"], "10.0.0.1, 10.0.0.2,203.0.113.7");
    assert_eq!(h["x-forwarded-port"], "8443");
    assert_eq!(h["x-forwarded-proto"], "https");
    assert_eq!(h["x-forwarded-host"], "localhost:8443");

    // A WebSocket: ws/wss, no x-forwarded-host; no port in the Host means
    // the scheme's.
    let mut h = HeaderMap::new();
    h.insert(header::HOST, "app.test".parse().unwrap());
    let plain = crate::tls::ClientConn {
        encrypted: false,
        ..conn
    };
    crate::tls::with_client_conn(plain, async { add_forwarded_headers(&mut h, true) }).await;
    assert_eq!(h["x-forwarded-for"], "203.0.113.7");
    assert_eq!(h["x-forwarded-port"], "80");
    assert_eq!(h["x-forwarded-proto"], "ws");
    assert!(!h.contains_key("x-forwarded-host"));
}

// The WebSocket proxy applies `xfwd` to the upgrade it sends the target.
#[tokio::test]
async fn websocket_upgrade_carries_forwarded_headers_with_xfwd() {
    let entry: oj_config::ProxyEntry =
        serde_json::from_str(r#"{"target":"ws://127.0.0.1:9","ws":true,"xfwd":true}"#).unwrap();
    let mut h = HeaderMap::new();
    h.insert(header::HOST, "localhost:5173".parse().unwrap());
    let conn = crate::tls::ClientConn {
        addr: "[2001:db8::1]:4000".parse().unwrap(),
        encrypted: true,
    };
    let req = crate::tls::with_client_conn(conn, async {
        upstream_ws_request(
            "ws://127.0.0.1:9/socket",
            &h,
            Some(&ProxyRoute::new("/socket".into(), entry.clone())),
        )
        .unwrap()
    })
    .await;
    assert_eq!(req.headers()["x-forwarded-for"], "2001:db8::1");
    assert_eq!(req.headers()["x-forwarded-port"], "5173");
    assert_eq!(req.headers()["x-forwarded-proto"], "wss");
}

// http-proxy's `headers`: an entry's value over the browser's; a name or
// value http cannot carry is skipped, the rest still set.
#[test]
fn entry_headers_follow_http_proxy() {
    let r = route(
        r#"{"target":"http://127.0.0.1:9","headers":{"x-dev-key":"k1","accept":"text/plain","bad name":"x","x-nl":"a\nb"}}"#,
    );
    assert_eq!(
        r.headers.len(),
        2,
        "the bad name and value are left out at boot"
    );
    let mut h = HeaderMap::new();
    h.insert(header::ACCEPT, "*/*".parse().unwrap());
    h.insert(header::COOKIE, "s=1".parse().unwrap());
    set_entry_headers(&mut h, &r.headers);
    assert_eq!(h["x-dev-key"], "k1");
    assert_eq!(h["accept"], "text/plain", "the entry's value wins");
    set_entry_headers(
        &mut h,
        &route(r#"{"target":"http://127.0.0.1:9","headers":{"X-Dev-Key":"k2"}}"#).headers,
    );
    assert_eq!(h["x-dev-key"], "k2", "a name is read whatever its case");
    assert_eq!(h.get_all("x-dev-key").iter().count(), 1);
    assert_eq!(
        h["cookie"], "s=1",
        "a browser header the entry does not name stays"
    );
    assert!(!h.contains_key("bad name") && !h.contains_key("x-nl"));
    assert_eq!(h.len(), 3);
    let mut none = HeaderMap::new();
    set_entry_headers(&mut none, &route(r#""http://127.0.0.1:9""#).headers);
    set_entry_headers(
        &mut none,
        &route(r#"{"target":"http://127.0.0.1:9"}"#).headers,
    );
    assert!(none.is_empty());
}

// A `{from, to}` rewrite is a regex over path plus query with a JS
// replacement, as the plugin host runs it; a `from` that does not compile
// is taken literally.
#[test]
fn object_rewrites_run_as_the_host_runs_them() {
    let target = |from: &str, to: &str, path: &str, query: Option<&str>| {
        let r = route(&format!(
            r#"{{"target":"http://t/","rewrite":{{"from":{from:?},"to":{to:?}}}}}"#
        ));
        proxy_target(&r, path, query).unwrap()
    };
    assert_eq!(target("^/api", "", "/api/x", Some("a=1")), "http://t/x?a=1");
    assert_eq!(
        target(r"^/api/(v\d+)", "/$1", "/api/v2/x", None),
        "http://t/v2/x"
    );
    assert_eq!(target("^/api/?", "/", "/api", None), "http://t/");
    assert_eq!(
        target(r"^/(\w+)", "/$1-$1x$&", "/a/b", None),
        "http://t/a-ax/a/b"
    );
    assert_eq!(
        target(r"\?v=(\d+)$", "/$1", "/f", Some("v=3")),
        "http://t/f/3"
    );
    assert_eq!(
        target("/api", "/x", "/a/api/api", None),
        "http://t/a/x/api",
        "once"
    );
    assert_eq!(
        target("^/api(?=/)", "", "/api/x", None),
        "http://t/api/x",
        "a lookahead is literal"
    );
    assert_eq!(
        target("x$", "y$$", "/ax", None),
        "http://t/ay$",
        "a literal dollar"
    );
    assert_eq!(
        proxy_target(&route(r#""http://t""#), "/p", Some("q")).unwrap(),
        "http://t/p?q"
    );
}

fn rewriting_route(target: &str) -> ProxyRoute {
    ProxyRoute::new(
        "/api".into(),
        serde_json::from_value(serde_json::json!({
            "target": target,
            "ws": true,
            "changeOrigin": true,
            "headers": { "x-dev-key": "configured" },
            "rewrite": { "from": "^/api", "to": "" }
        }))
        .unwrap(),
    )
}

#[test]
fn rewritten_targets_keep_the_configured_authority() {
    // This is how the old concatenation is parsed by the HTTP client.
    let old = reqwest::Url::parse("http://upstream.test@other.test/x").unwrap();
    assert_eq!(old.host_str(), Some("other.test"));

    for base in [
        "http://upstream.test:8123",
        "https://user:password@upstream.test/base/",
        "ws://[::1]:8123/base/",
        "wss://upstream.test/",
    ] {
        let routes = [rewriting_route(base)];
        let configured = reqwest::Url::parse(base).unwrap();
        for suffix in [
            "@other.test/x",
            "//other.test/x",
            "\\\\other.test/x",
            "/\\other.test/x",
            "http://other.test/x",
            "%40other.test/x",
            "/%2f%2fother.test/x",
            "?@other.test/x",
            "#@other.test/x",
            "",
            "/normal?q=%2F&next=//other.test",
        ] {
            let incoming = format!("/api{suffix}");
            let selected = select_proxy(&routes, &incoming).unwrap();
            let built = proxy_target(selected, &incoming, None).unwrap();
            let parsed = reqwest::Url::parse(&built).unwrap();
            assert_eq!(parsed.scheme(), configured.scheme(), "{built}");
            assert_eq!(parsed.host_str(), configured.host_str(), "{built}");
            assert_eq!(parsed.port(), configured.port(), "{built}");
            assert_eq!(parsed.username(), configured.username(), "{built}");
            assert_eq!(parsed.password(), configured.password(), "{built}");
            assert!(parsed.fragment().is_none(), "{built}");
            // The WebSocket consumer parses with http::Uri instead of Url.
            let ws: Uri = ws_target_url(&built).parse().unwrap();
            let configured_ws: Uri = ws_target_url(configured.as_str()).parse().unwrap();
            assert_eq!(ws.authority(), configured_ws.authority(), "{built}");
        }
    }
    assert_eq!(
        proxy_target(
            &rewriting_route("http://t/base///"),
            "/api/x%2Fy",
            Some("q=%2F")
        )
        .unwrap(),
        "http://t/base/x%2Fy?q=%2F"
    );
    assert_eq!(
        proxy_target(&rewriting_route("http://t/base/"), "/api", None).unwrap(),
        "http://t/base"
    );
    assert_eq!(
        proxy_target(&rewriting_route("http://t"), "/api", Some("q=1")).unwrap(),
        "http://t/?q=1"
    );
    for invalid in [
        "",
        "/relative",
        "//other.test",
        "http://",
        "http://t:bad",
        "file:///tmp/x",
        "ftp://t/x",
    ] {
        assert!(proxy_target(&rewriting_route(invalid), "/api@other.test/x", None).is_err());
    }
}

#[tokio::test]
async fn rewritten_http_requests_reach_only_the_configured_upstream() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let unintended = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = unintended.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(
        |method: Method, uri: Uri, h: HeaderMap, body: String| async move {
            format!(
                "{method} {uri} {} {} {} {body}",
                h[header::COOKIE].to_str().unwrap(),
                h[header::AUTHORIZATION].to_str().unwrap(),
                h["x-dev-key"].to_str().unwrap()
            )
        },
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let r = rewriting_route(&format!("http://127.0.0.1:{port}"));
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, "sid=1".parse().unwrap());
    headers.insert(header::AUTHORIZATION, "Bearer test".parse().unwrap());
    set_entry_headers(&mut headers, &r.headers);
    for suffix in [format!("@127.0.0.1:{other}/x"), "/normal".into()] {
        let target = proxy_target(&r, &format!("/api{suffix}"), Some("q=1")).unwrap();
        let response = plugin_mw::browser_hop_client(false)
            .post(&target)
            .headers(headers.clone())
            .body("payload")
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.text().await.unwrap(),
            format!(
                "POST /{}?q=1 sid=1 Bearer test configured payload",
                suffix.trim_start_matches('/')
            )
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), unintended.accept())
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn rewritten_websockets_reach_only_the_configured_upstream() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let unintended = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = unintended.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut seen = String::new();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                |req: &ts::handshake::server::Request, response: ts::handshake::server::Response| {
                    seen = format!(
                        "{} {} {} {}",
                        req.uri(),
                        req.headers()[header::COOKIE].to_str().unwrap(),
                        req.headers()[header::AUTHORIZATION].to_str().unwrap(),
                        req.headers()["x-dev-key"].to_str().unwrap()
                    );
                    Ok(response)
                },
            )
            .await
            .unwrap();
            socket.send(ts::Message::Text(seen.into())).await.unwrap();
        }
    });
    let r = rewriting_route(&format!("http://127.0.0.1:{port}"));
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, "sid=1".parse().unwrap());
    headers.insert(header::AUTHORIZATION, "Bearer test".parse().unwrap());
    for suffix in [format!("@127.0.0.1:{other}/x"), "/normal".into()] {
        let target = proxy_target(&r, &format!("/api{suffix}"), Some("q=1")).unwrap();
        let request = upstream_ws_request(&ws_target_url(&target), &headers, Some(&r)).unwrap();
        let (mut socket, _) = tokio::time::timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(request),
        )
        .await
        .unwrap()
        .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            message.into_text().unwrap().as_str(),
            format!(
                "/{}?q=1 sid=1 Bearer test configured",
                suffix.trim_start_matches('/')
            )
        );
    }
    server.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), unintended.accept())
            .await
            .is_err()
    );
}

// On the upgrade the entry's headers are set too, and `changeOrigin` puts
// the target's Host over an entry header of that name, as http-proxy orders
// it; without `changeOrigin` the entry's Host is sent.
#[test]
fn websocket_upgrade_carries_the_entry_headers() {
    let h = {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "localhost:5173".parse().unwrap());
        h.insert("x-dev-key", "browser".parse().unwrap());
        h
    };
    let json = |change_origin: bool| {
        format!(
            r#"{{"target":"ws://127.0.0.1:9","ws":true,"changeOrigin":{change_origin},"headers":{{"x-dev-key":"k3","host":"named.test"}}}}"#
        )
    };
    let entry: oj_config::ProxyEntry = serde_json::from_str(&json(true)).unwrap();
    let req = upstream_ws_request(
        "ws://127.0.0.1:9/socket",
        &h,
        Some(&ProxyRoute::new("/socket".into(), entry.clone())),
    )
    .unwrap();
    assert_eq!(req.headers()["x-dev-key"], "k3");
    assert_eq!(req.headers()["host"], "127.0.0.1:9");
    assert_eq!(
        req.headers()["upgrade"],
        "websocket",
        "the handshake headers stay"
    );
    let entry: oj_config::ProxyEntry = serde_json::from_str(&json(false)).unwrap();
    let req = upstream_ws_request(
        "ws://127.0.0.1:9/socket",
        &h,
        Some(&ProxyRoute::new("/socket".into(), entry.clone())),
    )
    .unwrap();
    assert_eq!(req.headers()["host"], "named.test");
    // `rewriteWsOrigin` runs after the headers in Vite, so its Origin wins.
    let entry: oj_config::ProxyEntry = serde_json::from_str(
        r#"{"target":"ws://127.0.0.1:9","ws":true,"rewriteWsOrigin":true,"headers":{"origin":"http://named.test"}}"#,
    )
    .unwrap();
    let mut with_origin = h.clone();
    with_origin.insert(header::ORIGIN, "http://localhost:5173".parse().unwrap());
    let req = upstream_ws_request(
        "ws://127.0.0.1:9/socket",
        &with_origin,
        Some(&ProxyRoute::new("/socket".into(), entry.clone())),
    )
    .unwrap();
    assert_eq!(req.headers()["origin"], "http://127.0.0.1:9");
    // An entry's Origin counts as one the request carries, as in Vite; a
    // request with none sent gets none.
    let req = upstream_ws_request(
        "ws://127.0.0.1:9/socket",
        &h,
        Some(&ProxyRoute::new("/socket".into(), entry.clone())),
    )
    .unwrap();
    assert_eq!(req.headers()["origin"], "http://127.0.0.1:9");
    let no_header: oj_config::ProxyEntry = serde_json::from_str(
        r#"{"target":"ws://127.0.0.1:9","ws":true,"rewriteWsOrigin":true,"headers":{"x-k":"1"}}"#,
    )
    .unwrap();
    let req = upstream_ws_request(
        "ws://127.0.0.1:9/socket",
        &h,
        Some(&ProxyRoute::new("/socket".into(), no_header)),
    )
    .unwrap();
    assert!(!req.headers().contains_key("origin"));
}

// The loopback hop carries the connection and drops a client's copy.
#[tokio::test]
async fn loopback_hop_carries_the_connection_privately() {
    let mut h = HeaderMap::new();
    h.insert(header::HOST, "localhost:5173".parse().unwrap());
    h.insert("x-oj-remote-address", "6.6.6.6".parse().unwrap());
    h.insert("x-oj-encrypted", "1".parse().unwrap());
    let spoofed = plugin_mw::loopback_request_headers(&h);
    assert!(
        !spoofed
            .iter()
            .any(|(n, _)| n.as_str() == "x-oj-remote-address" || n.as_str() == "x-oj-encrypted"),
        "{spoofed:?}"
    );
    let conn = crate::tls::ClientConn {
        addr: "203.0.113.7:5555".parse().unwrap(),
        encrypted: false,
    };
    let carried =
        crate::tls::with_client_conn(conn, async { plugin_mw::loopback_request_headers(&h) }).await;
    let get = |name: &str| {
        carried
            .iter()
            .filter(|(n, _)| n.as_str() == name)
            .map(|(_, v)| v.to_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(get("x-oj-remote-address"), ["203.0.113.7"]);
    assert!(get("x-oj-encrypted").is_empty());
}
