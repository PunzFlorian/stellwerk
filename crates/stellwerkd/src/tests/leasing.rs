//! Leases over HTTP: claim, renew, release and tokens, also while an operation runs.

use super::*;

#[tokio::test]
async fn auto_attach_claim_flash_and_auth() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    let b = d.wait_state(B, "attached").await;
    assert_eq!(b["chip"], "esp32s3");
    assert_eq!(b["lease"], Value::Null);

    let token = d.claim("public", 600).await;
    assert_eq!(d.board(B).await["lease"]["holder"], "agent-1");

    assert_eq!(d.flash(Some(&token)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(d.fake.world().log, ["flash /fw/app.elf"]);

    let (s, v) = d.flash(None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthorized"))
    );
    let (s, _) = d.flash(Some("not-hex")).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = d.flash(Some(&"0".repeat(32))).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_held"))
    );

    let reset = format!("/boards/{B}/reset");
    assert_eq!(
        d.call(Method::POST, &reset, Some(&token), None).await.0,
        StatusCode::NO_CONTENT
    );
    let lease = format!("/boards/{B}/lease");
    assert_eq!(
        d.call(Method::DELETE, &lease, Some(&token), None).await.0,
        StatusCode::NO_CONTENT
    );
    let (s, v) = d.json(Method::POST, &reset, Some(&token), None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_held"))
    );
}

#[tokio::test]
async fn claim_errors_map_to_status() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let lease = format!("/boards/{B}/lease");
    let bad_ttl = json!({"holder": "a", "purpose": "p", "read": "public", "ttl_secs": 0});
    let (s, v) = d.json(Method::POST, &lease, None, Some(bad_ttl)).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_ttl"))
    );
    let (s, v) = d
        .json(
            Method::POST,
            "/boards/nope/lease",
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("absent"))
    );
    assert_eq!(v["message"], "board nope not present");
    for op in ["attach", "detach"] {
        let uri = format!("/boards/nope/{op}");
        let (_, v) = d.json(Method::POST, &uri, None, None).await;
        assert_eq!(v["message"], "board nope not present", "{op}");
    }
    let (s, v) = d
        .json(Method::POST, &lease, None, Some(json!({"holder": 1})))
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("bad_request"))
    );
}

#[tokio::test]
async fn renew_only_extends() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let lease = format!("/boards/{B}/lease");
    let (s, v) = d
        .json(
            Method::PUT,
            &lease,
            Some(&token),
            Some(json!({"ttl_secs": 60})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["expires_in_secs"].as_u64().unwrap() > 590);
}

#[tokio::test]
async fn claim_read_defaults_to_public() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let body = json!({"holder": "agent-1", "purpose": "test", "ttl_secs": 60});
    let (s, v) = d
        .json(
            Method::POST,
            &format!("/boards/{B}/lease"),
            None,
            Some(body),
        )
        .await;
    assert_eq!(
        (s, &v["lease"]["read"]),
        (StatusCode::OK, &json!("public")),
        "{v}"
    );
}

#[tokio::test]
async fn running_operation_refuses_release() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    for op in ["flash", "reset", "serial"] {
        let running = d.hold(op, &token).await;
        let (s, v) = d.release(&token).await;
        assert_eq!(
            (s, v["code"].as_str()),
            (StatusCode::CONFLICT, Some("running")),
            "{op}"
        );
        assert_eq!(d.claim_code().await, "busy", "{op}");
        d.fake.world().hold = false;
        assert_eq!(running.await.unwrap(), StatusCode::NO_CONTENT, "{op}");
    }
    assert_eq!(d.release(&token).await.0, StatusCode::NO_CONTENT);
    assert_eq!(d.claim_code().await, "ok");
}

#[tokio::test]
async fn lease_stays_live_until_the_operation_ends() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("private", 1).await;
    let running = d.hold("reset", &token).await;
    d.feed(b"secret");
    tokio::time::sleep(Duration::from_millis(1100)).await;

    assert_eq!(d.board(B).await["lease"]["expires_in_secs"], 0);
    assert_eq!(d.claim_code().await, "busy");
    let detach = format!("/boards/{B}/detach");
    let (_, v) = d.json(Method::POST, &detach, None, None).await;
    assert_eq!(v["code"], "busy");
    let serial = format!("/boards/{B}/serial?wait_ms=200");
    let (_, v) = d.json(Method::GET, &serial, None, None).await;
    assert_eq!(v["code"], "busy");

    d.fake.world().hold = false;
    assert_eq!(running.await.unwrap(), StatusCode::NO_CONTENT);
    assert_eq!(d.board(B).await["lease"], Value::Null);
    let (s, _, body) = d.call(Method::GET, &serial, None, None).await;
    assert_eq!((s, body.len()), (StatusCode::OK, 0));
    assert_eq!(d.claim_code().await, "ok");
}

#[tokio::test]
async fn renew_during_an_operation_keeps_the_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 1).await;
    let running = d.hold("reset", &token).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (uri, ttl) = (format!("/boards/{B}/lease"), json!({"ttl_secs": 60}));
    let (s, _) = d.json(Method::PUT, &uri, Some(&token), Some(ttl)).await;
    assert_eq!(s, StatusCode::OK);
    d.fake.world().hold = false;
    assert_eq!(running.await.unwrap(), StatusCode::NO_CONTENT);
    d.reset_works(&token).await;
}

#[tokio::test]
async fn write_stops_when_the_lease_time_is_used_up() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 1).await;
    // The board never takes the data: `hold` stays set.
    let write = d.hold("serial", &token).await;
    let status = tokio::time::timeout(Duration::from_secs(5), write).await;
    assert_eq!(status.unwrap().unwrap(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(d.claim_code().await, "ok");
}

#[tokio::test]
async fn next_holder_waits_until_the_port_is_reopened() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let write = d.hold("serial", &token).await;
    d.fake.world().hold_reopen = true;
    // The client is gone.
    write.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(d.release(&token).await.1["code"], "running");
    assert_eq!(d.claim_code().await, "busy");
    let serial = format!("/boards/{B}/serial?wait_ms=10");
    let (s, _, _) = d.call(Method::GET, &serial, None, None).await;
    assert_eq!(s, StatusCode::OK);

    {
        let mut w = d.fake.world();
        w.hold = false;
        w.hold_reopen = false;
    }
    while d.release(&token).await.0 != StatusCode::NO_CONTENT {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let next = d.claim("public", 60).await;
    d.reset_works(&next).await;
    assert_eq!(d.fake.world().log, ["reopened", "reset"]);
}

#[tokio::test]
async fn replug_during_an_operation_frees_the_lease_when_it_ends() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let running = d.hold("flash", &token).await;
    d.fake.world().devices[0].1 = 2;
    for _ in 0..300 {
        if d.fake.world().attaches == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(d.release(&token).await.1["code"], "running");
    d.fake.world().hold = false;
    running.await.unwrap();
    d.wait_reattached(&token).await;
}
