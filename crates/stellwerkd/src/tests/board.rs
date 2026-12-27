//! Discovery and the per-board thread: attach, detach, replug, unplug and recovery.

use super::*;

#[tokio::test]
async fn queued_command_names_the_board_that_left() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let running = d.hold("reset", &token).await;
    let uri = format!("/boards/{B}/reset");
    let queued = d.json(Method::POST, &uri, Some(&token), None);
    let unplug = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        d.fake.world().devices.clear();
        d.wait_state(B, "absent").await;
        d.fake.world().hold = false;
    };
    let ((s, v), ()) = tokio::join!(queued, unplug);
    let message = format!("board {B} not present");
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v, json!({"code": "absent", "message": message}));
    running.await.unwrap();
}

#[tokio::test]
async fn panic_in_attach_does_not_stop_discovery() {
    let d = start(&[(B, 1, Behaviour::Panic)], false);
    d.wait_state(B, "detached").await;
    let uri = format!("/boards/{B}/attach");
    let (s, v) = d.json(Method::POST, &uri, None, None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["message"], "attach failed: panicked: fake attach panic");
    // Discovery still runs and retries.
    d.fake.world().devices[0].2 = Behaviour::Ok;
    d.wait_state(B, "attached").await;
}

#[tokio::test]
async fn panic_outside_a_command_reattaches() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().panic_read = true;
    d.wait_reattached(&token).await;
}

#[tokio::test]
async fn replug_with_new_device_id_reattaches() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().devices[0].1 = 2;
    for _ in 0..300 {
        if d.fake.world().attaches == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(d.fake.world().attaches, 2);
    d.wait_state(B, "attached").await;
    let reset = format!("/boards/{B}/reset");
    assert_eq!(
        d.call(Method::POST, &reset, Some(&token), None).await.0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn unplug_lists_board_absent_and_keeps_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().devices.clear();
    let b = d.wait_state(B, "absent").await;
    assert_eq!(b["lease"]["holder"], "agent-1");
    assert!(b["chip"].is_null());
    let reset = format!("/boards/{B}/reset");
    assert_eq!(
        d.call(Method::POST, &reset, Some(&token), None).await.0,
        StatusCode::NOT_FOUND
    );
    let lease = format!("/boards/{B}/lease");
    let (s, _) = d
        .json(
            Method::PUT,
            &lease,
            Some(&token),
            Some(json!({"ttl_secs": 60})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn held_and_unsupported_boards_are_listed_not_attached() {
    let d = start(
        &[
            ("held", 1, Behaviour::Held),
            ("c3", 2, Behaviour::Unsupported),
        ],
        true,
    );
    d.wait_state("held", "held_elsewhere").await;
    let c3 = d.wait_state("c3", "unsupported").await;
    assert_eq!(c3["chip"], "IDCODE [0x00005c25]");
    let (s, v) = d.json(Method::POST, "/boards/c3/attach", None, None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("unsupported"))
    );
    let (s, v) = d
        .json(
            Method::POST,
            "/boards/c3/lease",
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("unsupported"))
    );
    assert_eq!(v["message"], "unsupported chip: IDCODE [0x00005c25]");
    let (s, v) = d
        .json(
            Method::POST,
            "/boards/held/lease",
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("held_elsewhere"))
    );
    let (s, v) = d.json(Method::GET, "/boards/held/serial", None, None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("held_elsewhere"))
    );

    // Once the other process lets go, the retry attaches it.
    d.fake.world().devices[0].2 = Behaviour::Ok;
    d.wait_state("held", "attached").await;
}

#[tokio::test]
async fn manual_mode_attach_and_detach() {
    let d = start(&[(B, 1, Behaviour::Ok)], false);
    d.wait_state(B, "detached").await;
    assert_eq!(d.fake.world().attaches, 0);
    let (attach, detach) = (format!("/boards/{B}/attach"), format!("/boards/{B}/detach"));
    assert_eq!(
        d.call(Method::POST, &attach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(d.board(B).await["state"], "attached");

    let token = d.claim("public", 600).await;
    let (s, v) = d.json(Method::POST, &detach, None, None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("busy"))
    );
    let lease = format!("/boards/{B}/lease");
    d.call(Method::DELETE, &lease, Some(&token), None).await;
    assert_eq!(
        d.call(Method::POST, &detach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    // 204 means the daemon no longer holds the hardware.
    assert_eq!(d.fake.world().log.last().unwrap(), "released");
    assert_eq!(d.board(B).await["state"], "detached");
    let (s, v) = d
        .json(
            Method::POST,
            &lease,
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("detached"))
    );
}

#[tokio::test]
async fn board_being_attached_says_retry() {
    let d = start(&[(B, 1, Behaviour::Fail)], true);
    d.wait_state(B, "detached").await;
    let body = json!({"holder": "a", "purpose": "p", "ttl_secs": 60});
    let lease = format!("/boards/{B}/lease");
    let (s, v) = d.json(Method::POST, &lease, None, Some(body)).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["message"], "board is being re-attached, retry");
    let token = "00".repeat(16);
    let reset = format!("/boards/{B}/reset");
    let (s, v) = d.json(Method::POST, &reset, Some(&token), None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["message"], "board is being re-attached, retry");
}

#[tokio::test]
async fn auto_mode_detach_holds_until_replug() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let detach = format!("/boards/{B}/detach");
    assert_eq!(
        d.call(Method::POST, &detach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(d.board(B).await["state"], "detached");
    assert_eq!(d.fake.world().attaches, 1);
    d.fake.world().devices[0].1 = 2;
    d.wait_state(B, "attached").await;
}
