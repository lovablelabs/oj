use super::*;

fn bridge() -> Arc<ViewerBridge> {
    Arc::new(ViewerBridge::default())
}

fn answer(request_id: &str, ok: bool) -> serde_json::Value {
    let mut data = serde_json::json!({ "request_id": request_id, "ok": ok, "duration_ms": 3 });
    if ok {
        data["value"] = serde_json::json!({ "title": "t" });
    } else {
        data["error"] = serde_json::json!({ "name": "Error", "message": "boom" });
    }
    data
}

/// Waits until `send` has a frame on the broadcast, then answers it for
/// each viewer with `reply`, as the pages would.
async fn pages_answer(
    bridge: Arc<ViewerBridge>,
    mut rx: broadcast::Receiver<String>,
    viewers: Vec<Arc<Viewer>>,
    reply: impl Fn(usize, &str) -> Option<serde_json::Value> + Send + 'static,
) -> serde_json::Value {
    let frame: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
    assert_eq!(frame["type"], "custom");
    assert_eq!(frame["event"], EXECUTE_EVENT);
    let request_id = frame["data"]["request_id"].as_str().unwrap().to_string();
    for (i, viewer) in viewers.iter().enumerate() {
        if let Some(data) = reply(i, &request_id) {
            bridge.record(viewer, &data);
        }
    }
    frame
}

#[test]
fn connections_are_counted_and_numbered_in_order() {
    let bridge = bridge();
    assert_eq!(bridge.viewer_count(), 0);
    let first = bridge.connect();
    let second = bridge.connect();
    assert_eq!((first.id(), second.id()), (1, 2));
    assert_eq!(bridge.viewer_count(), 2);
    // A page gone leaves the count; its number is never given again.
    drop(first);
    assert_eq!(bridge.viewer_count(), 1);
    let third = bridge.connect();
    assert_eq!(third.id(), 3);
    assert_eq!(bridge.viewer_count(), 2);
}

#[test]
fn an_execute_request_is_the_body_checked() {
    let parsed = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":250}"#).unwrap();
    assert_eq!(parsed.code, "return 1");
    assert_eq!(parsed.timeout, std::time::Duration::from_millis(250));
    // The timeout: 1500 unsaid, a non-number or NaN too, and held to 1..=5000.
    for (body, ms) in [
        (r#"{"code":"x"}"#, 1500),
        (r#"{"code":"x","timeout_ms":"soon"}"#, 1500),
        (r#"{"code":"x","timeout_ms":0}"#, 1),
        (r#"{"code":"x","timeout_ms":-7}"#, 1),
        (r#"{"code":"x","timeout_ms":99999}"#, 5000),
        (r#"{"code":"x","timeout_ms":2500.9}"#, 2500),
    ] {
        assert_eq!(
            ExecuteRequest::parse(body.as_bytes()).unwrap().timeout,
            std::time::Duration::from_millis(ms),
            "{body}"
        );
    }
    for (body, error) in [
        ("not json", "invalid_json"),
        ("[1]", "body must be a JSON object"),
        ("{}", "code must be a non-empty string"),
        (r#"{"code":"   "}"#, "code must be a non-empty string"),
        (r#"{"code":7}"#, "code must be a non-empty string"),
    ] {
        assert_eq!(
            ExecuteRequest::parse(body.as_bytes()).unwrap_err(),
            error,
            "{body}"
        );
    }
    let long = format!(r#"{{"code":"{}"}}"#, "x".repeat(MAX_CODE_CHARS + 1));
    assert_eq!(
        ExecuteRequest::parse(long.as_bytes()).unwrap_err(),
        "code must be at most 51200 characters"
    );
    let at_cap = format!(r#"{{"code":"{}"}}"#, "é".repeat(MAX_CODE_CHARS));
    assert!(
        ExecuteRequest::parse(at_cap.as_bytes()).is_ok(),
        "chars, not bytes"
    );
}

#[tokio::test]
async fn no_viewer_answers_at_once_and_sends_nothing() {
    let bridge = bridge();
    let (tx, mut rx) = broadcast::channel::<String>(4);
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":5000}"#).unwrap();
    let started = std::time::Instant::now();
    let out = bridge.execute(&tx, request).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(out["viewer_count"], 0);
    assert_eq!(out["responded_count"], 0);
    assert_eq!(out["timed_out_count"], 0);
    assert_eq!(out["results"], serde_json::json!([]));
    assert!(out["request_id"].as_str().unwrap().starts_with("exec-"));
    assert!(rx.try_recv().is_err(), "nothing broadcast");
    assert!(bridge.pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn every_viewer_answering_ends_the_wait_before_the_timeout() {
    let bridge = bridge();
    let (tx, rx) = broadcast::channel::<String>(4);
    let viewers = vec![Arc::new(bridge.connect()), Arc::new(bridge.connect())];
    let pages = tokio::spawn(pages_answer(
        Arc::clone(&bridge),
        rx,
        viewers.clone(),
        |i, id| Some(answer(id, i == 0)),
    ));
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":5000}"#).unwrap();
    let started = std::time::Instant::now();
    let out = bridge.execute(&tx, request).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "answered, not timed out"
    );
    let frame = pages.await.unwrap();
    assert_eq!(frame["data"]["code"], "return 1");
    assert_eq!(frame["data"]["request_id"], out["request_id"]);
    assert_eq!(out["viewer_count"], 2);
    assert_eq!(out["responded_count"], 2);
    assert_eq!(out["timed_out_count"], 0);
    let results = out["results"].as_array().unwrap();
    assert_eq!(results[0]["viewer_id"], "1");
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[0]["value"], serde_json::json!({ "title": "t" }));
    assert!(results[0].get("error").is_none());
    assert_eq!(results[1]["viewer_id"], "2");
    assert_eq!(results[1]["ok"], false);
    assert_eq!(results[1]["error"]["message"], "boom");
    assert!(results[1].get("value").is_none());
    assert_eq!(results[1]["duration_ms"], 3);
    assert!(
        bridge.pending.lock().unwrap().is_empty(),
        "the request is forgotten"
    );
}

#[tokio::test]
async fn a_silent_viewer_is_waited_for_until_the_timeout_then_counted_out() {
    let bridge = bridge();
    let (tx, rx) = broadcast::channel::<String>(4);
    let viewers = vec![Arc::new(bridge.connect()), Arc::new(bridge.connect())];
    tokio::spawn(pages_answer(
        Arc::clone(&bridge),
        rx,
        viewers.clone(),
        |i, id| (i == 0).then(|| answer(id, true)),
    ));
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":300}"#).unwrap();
    let started = std::time::Instant::now();
    let out = bridge.execute(&tx, request).await;
    let took = started.elapsed();
    assert!(
        took >= std::time::Duration::from_millis(300),
        "waited the timeout: {took:?}"
    );
    assert!(took < std::time::Duration::from_secs(3));
    assert_eq!(out["viewer_count"], 2);
    assert_eq!(out["responded_count"], 1);
    assert_eq!(out["timed_out_count"], 1);
    assert_eq!(out["results"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_viewer_leaving_mid_request_is_not_waited_for() {
    let bridge = bridge();
    let (tx, mut rx) = broadcast::channel::<String>(4);
    let stays = Arc::new(bridge.connect());
    let leaves = bridge.connect();
    let answering = {
        let bridge = Arc::clone(&bridge);
        let stays = Arc::clone(&stays);
        tokio::spawn(async move {
            let frame: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            let id = frame["data"]["request_id"].as_str().unwrap();
            bridge.record(&stays, &answer(id, true));
            drop(leaves);
        })
    };
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":5000}"#).unwrap();
    let started = std::time::Instant::now();
    let out = bridge.execute(&tx, request).await;
    answering.await.unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the leaver did not hold it"
    );
    assert_eq!(out["viewer_count"], 2);
    assert_eq!(out["responded_count"], 1);
    assert_eq!(out["left_count"], 1, "gone, not silent: {out}");
    assert_eq!(out["timed_out_count"], 0);
}

#[tokio::test]
async fn a_viewer_connecting_after_the_send_is_not_asked() {
    let bridge = bridge();
    let (tx, rx) = broadcast::channel::<String>(4);
    let first = Arc::new(bridge.connect());
    let late = {
        let bridge = Arc::clone(&bridge);
        let first = Arc::clone(&first);
        tokio::spawn(async move {
            pages_answer(Arc::clone(&bridge), rx, vec![first], |_, id| {
                Some(answer(id, true))
            })
            .await;
            bridge.connect()
        })
    };
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":5000}"#).unwrap();
    let out = bridge.execute(&tx, request).await;
    let late = late.await.unwrap();
    assert_eq!(out["viewer_count"], 1);
    assert_eq!(out["responded_count"], 1);
    assert_eq!(late.id(), 2);
}

#[test]
fn answers_that_fit_no_request_or_the_wrong_shape_are_dropped() {
    let bridge = bridge();
    let viewer = bridge.connect();
    let other = bridge.connect();
    bridge.pending.lock().unwrap().insert(
        "exec-1".into(),
        Pending {
            asked: [viewer.id(), other.id()].into_iter().collect(),
            results: Default::default(),
        },
    );
    // Unknown request, no id, ok not a boolean, no duration: dropped.
    bridge.record(&viewer, &answer("exec-9", true));
    bridge.record(
        &viewer,
        &serde_json::json!({ "ok": true, "duration_ms": 1 }),
    );
    bridge.record(
        &viewer,
        &serde_json::json!({ "request_id": "exec-1", "ok": "yes", "duration_ms": 1 }),
    );
    bridge.record(
        &viewer,
        &serde_json::json!({ "request_id": "exec-1", "ok": true }),
    );
    assert!(bridge.pending.lock().unwrap()["exec-1"].results.is_empty());
    // The first answer from a viewer counts; a second from it does not.
    bridge.record(&viewer, &answer("exec-1", true));
    bridge.record(&viewer, &answer("exec-1", false));
    bridge.record(&other, &answer("exec-1", false));
    let pending = bridge.pending.lock().unwrap();
    let results = &pending["exec-1"].results;
    assert_eq!(results.len(), 2);
    assert_eq!(results[&viewer.id()]["ok"], true);
    assert_eq!(results[&other.id()]["ok"], false);
    // A page that was not asked (it connected after the send) is not heard.
    drop(pending);
    let third = bridge.connect();
    bridge.record(&third, &answer("exec-1", true));
    assert!(!bridge.pending.lock().unwrap()["exec-1"]
        .results
        .contains_key(&third.id()));
    // A string error is the message as given.
    bridge
        .pending
        .lock()
        .unwrap()
        .get_mut("exec-1")
        .unwrap()
        .asked
        .insert(third.id());
    bridge.record(
        &third,
        &serde_json::json!({ "request_id": "exec-1", "ok": false, "duration_ms": 1, "error": "plain" }),
    );
    let pending = bridge.pending.lock().unwrap();
    assert_eq!(
        pending["exec-1"].results[&third.id()]["error"]["message"],
        "plain"
    );
}

#[tokio::test]
async fn an_answer_after_the_timeout_finds_no_request() {
    let bridge = bridge();
    let (tx, rx) = broadcast::channel::<String>(4);
    let viewer = Arc::new(bridge.connect());
    let silent = tokio::spawn(pages_answer(Arc::clone(&bridge), rx, vec![], |_, _| None));
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":50}"#).unwrap();
    let out = bridge.execute(&tx, request).await;
    silent.await.unwrap();
    assert_eq!(out["timed_out_count"], 1);
    bridge.record(&viewer, &answer(out["request_id"].as_str().unwrap(), true));
    assert!(bridge.pending.lock().unwrap().is_empty());
}

#[test]
fn a_page_told_to_reload_holds_the_bridge_until_a_connection_replaces_it() {
    let bridge = bridge();
    assert!(bridge.settled(), "nothing reloading");
    let first = bridge.connect();
    let second = bridge.connect();
    assert!(bridge.settled());
    first.reloading();
    second.reloading();
    assert!(!bridge.settled(), "two pages are reloading");
    drop(first);
    let _back = bridge.connect();
    assert!(!bridge.settled(), "one of two is back");
    drop(second);
    let _also_back = bridge.connect();
    assert!(bridge.settled(), "both are back");
    assert!(
        bridge.reloading.lock().unwrap().is_empty(),
        "met marks are forgotten"
    );
    assert_eq!(bridge.viewer_count(), 2);
}

#[test]
fn a_reload_mark_outlives_the_page_and_a_stale_one_is_forgotten() {
    let bridge = bridge();
    let page = bridge.connect();
    page.reloading();
    drop(page);
    assert!(!bridge.settled(), "the mark stays after the socket closes");
    // Aged past the window: the tab was closed, not reloaded.
    bridge
        .reloading
        .lock()
        .unwrap()
        .values_mut()
        .for_each(|(at, _)| {
            *at -= RELOAD_RETURNS_WITHIN + std::time::Duration::from_secs(1);
        });
    assert!(bridge.settled());
    assert!(bridge.reloading.lock().unwrap().is_empty());
}

#[tokio::test]
async fn execute_waits_for_a_reloading_page_then_asks_the_one_that_came_back() {
    let bridge = bridge();
    let (tx, mut rx) = broadcast::channel::<String>(4);
    let page = bridge.connect();
    page.reloading();
    let returned = {
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(page);
            let back = Arc::new(bridge.connect());
            let frame: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            let id = frame["data"]["request_id"].as_str().unwrap();
            bridge.record(&back, &answer(id, true));
            back
        })
    };
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":5000}"#).unwrap();
    let started = std::time::Instant::now();
    let out = bridge.execute(&tx, request).await;
    let back = returned.await.unwrap();
    let took = started.elapsed();
    assert!(
        took >= std::time::Duration::from_millis(200),
        "waited for the page: {took:?}"
    );
    assert!(took < std::time::Duration::from_secs(3));
    assert_eq!(out["viewer_count"], 1);
    assert_eq!(out["responded_count"], 1);
    assert_eq!(out["results"][0]["viewer_id"], back.id().to_string());
}

#[tokio::test]
async fn execute_gives_up_waiting_at_its_timeout_and_asks_whoever_is_there() {
    let bridge = bridge();
    let (tx, mut rx) = broadcast::channel::<String>(4);
    let gone = bridge.connect();
    gone.reloading();
    drop(gone);
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":300}"#).unwrap();
    let started = std::time::Instant::now();
    let out = bridge.execute(&tx, request).await;
    let took = started.elapsed();
    assert!(
        took >= std::time::Duration::from_millis(300),
        "waited the timeout: {took:?}"
    );
    assert!(took < std::time::Duration::from_secs(2), "once, not twice");
    assert_eq!(out["viewer_count"], 0);
    assert!(rx.try_recv().is_err(), "nothing to send to");
    assert!(!bridge.settled(), "the mark stays until its window passes");
}

#[test]
fn a_flush_marks_every_page_and_a_later_mark_keeps_the_first_count() {
    let bridge = bridge();
    let first = bridge.connect();
    let second = bridge.connect();
    bridge.reload_all();
    assert!(!bridge.settled(), "both pages are reloading");
    // A connection opens, then the socket loop marks the first page again as
    // it forwards the frame: the mark keeps the count from when the flush
    // decided, so this connection still counts toward it.
    let _third = bridge.connect();
    first.reloading();
    assert_eq!(
        bridge.reloading.lock().unwrap()[&first.id()].1,
        2,
        "the flush's count stands"
    );
    drop(second);
    let _fourth = bridge.connect();
    assert!(bridge.settled(), "two connections opened since the flush");
}

#[tokio::test]
async fn a_tool_hanging_up_mid_wait_takes_its_request_with_it() {
    let bridge = bridge();
    let (tx, _rx) = broadcast::channel::<String>(4);
    let _page = bridge.connect();
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":5000}"#).unwrap();
    let execute = {
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move { bridge.execute(&tx, request).await })
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while bridge.pending.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the execute never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // The HTTP client went away: axum drops the handler's future.
    execute.abort();
    let _ = execute.await;
    assert!(
        bridge.pending.lock().unwrap().is_empty(),
        "the entry left with the request"
    );
}

#[tokio::test]
async fn a_stale_mark_wakes_the_settle_wait_when_it_expires() {
    let bridge = bridge();
    let (tx, _rx) = broadcast::channel::<String>(4);
    let gone = bridge.connect();
    gone.reloading();
    drop(gone);
    // The mark is 300 ms from its window's end; the timeout is far longer.
    bridge
        .reloading
        .lock()
        .unwrap()
        .values_mut()
        .for_each(|(at, _)| {
            *at -= RELOAD_RETURNS_WITHIN - std::time::Duration::from_millis(300);
        });
    let request = ExecuteRequest::parse(br#"{"code":"return 1","timeout_ms":5000}"#).unwrap();
    let started = std::time::Instant::now();
    let out = bridge.execute(&tx, request).await;
    let took = started.elapsed();
    assert!(took >= std::time::Duration::from_millis(250), "{took:?}");
    assert!(
        took < std::time::Duration::from_secs(2),
        "woke at the expiry, not the timeout: {took:?}"
    );
    assert_eq!(out["viewer_count"], 0);
}

#[test]
fn an_answer_past_the_value_cap_is_recorded_as_a_failure() {
    let bridge = bridge();
    let viewer = bridge.connect();
    bridge.pending.lock().unwrap().insert(
        "exec-1".into(),
        Pending {
            asked: [viewer.id()].into_iter().collect(),
            results: Default::default(),
        },
    );
    let big = "x".repeat(MAX_VALUE_BYTES + 1);
    bridge.record(
        &viewer,
        &serde_json::json!({ "request_id": "exec-1", "ok": true, "value": big, "duration_ms": 1 }),
    );
    let pending = bridge.pending.lock().unwrap();
    let result = &pending["exec-1"].results[&viewer.id()];
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error"]["name"], "TooLarge", "{result}");
    assert!(result.get("value").is_none(), "{result}");
    assert!(result.to_string().len() < 4096, "{result}");
}
