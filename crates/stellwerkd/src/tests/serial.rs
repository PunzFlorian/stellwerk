//! Serial output and input: long-poll, writes, and what a private lease hides.

use super::*;

#[tokio::test]
async fn write_timeout_keeps_the_board() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().block_write = true;
    let serial = format!("/boards/{B}/serial");
    let (s, v) = d
        .json(Method::POST, &serial, Some(&token), Some(json!("help")))
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::GATEWAY_TIMEOUT, Some("write_timeout"))
    );
    d.reset_works(&token).await;
    assert_eq!(d.fake.world().attaches, 1);
}

#[tokio::test]
async fn serial_read_write_and_long_poll() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let serial = format!("/boards/{B}/serial");

    let (app, uri) = (d.app.clone(), format!("{serial}?since=0&wait_ms=5000"));
    let poll = tokio::spawn(async move {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let next = resp.headers()["stellwerk-next"]
            .to_str()
            .unwrap()
            .to_owned();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (next, body)
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    d.feed(b"boot ok\n");
    let (next, body) = tokio::time::timeout(Duration::from_secs(2), poll)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&body[..], b"boot ok\n");
    assert_eq!(next, "8");

    let (s, h, body) = d
        .call(Method::GET, &format!("{serial}?since=8"), None, None)
        .await;
    assert_eq!(
        (s, h["stellwerk-start"].as_str(), body.len()),
        (StatusCode::OK, "8", 0)
    );

    // Writing needs the lease.
    let mut req = Request::post(&serial);
    req = req.header("authorization", "Bearer 00000000000000000000000000000000");
    let resp = d
        .app
        .clone()
        .oneshot(req.body(Body::from("x")).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let token = d.claim("public", 600).await;
    let req = Request::post(&serial)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from("help\n"))
        .unwrap();
    assert_eq!(
        d.app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(d.fake.world().log, ["write help\n"]);
}

#[tokio::test]
async fn private_lease_hides_and_clears_serial() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let serial = format!("/boards/{B}/serial");
    d.feed(b"before");
    let read_all = |token: Option<String>| {
        let (d, serial) = (&d, &serial);
        async move {
            d.call(
                Method::GET,
                &format!("{serial}?since=0&wait_ms=500"),
                token.as_deref(),
                None,
            )
            .await
        }
    };
    assert_eq!(read_all(None).await.2, b"before");

    let token = d.claim("private", 600).await;
    // The ring is cleared when the private lease starts.
    let (s, h, body) = read_all(Some(token.clone())).await;
    assert_eq!(
        (s, body.len(), h["stellwerk-start"].as_str()),
        (StatusCode::OK, 0, "6")
    );
    d.feed(b"secret");
    assert_eq!(read_all(Some(token.clone())).await.2, b"secret");
    let (s, h, _) = read_all(None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{h:?}");

    // And again when it ends: nobody else sees what was sent under it.
    let lease = format!("/boards/{B}/lease");
    d.call(Method::DELETE, &lease, Some(&token), None).await;
    let (s, h, body) = read_all(None).await;
    assert_eq!(
        (s, body.len(), h["stellwerk-start"].as_str()),
        (StatusCode::OK, 0, "12")
    );
    // The tty input buffer is flushed on both changes, so leftovers do not leak.
    for _ in 0..200 {
        if d.fake
            .world()
            .log
            .iter()
            .filter(|l| *l == "clear input")
            .count()
            == 2
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("tty input not flushed twice: {:?}", d.fake.world().log);
}

#[test]
fn private_ring_cleared_on_passive_expiry() {
    use std::time::Instant;
    use stellwerk_core::ReadPolicy;
    let (tx, _rx) = mpsc::channel();
    let shared = Shared::new(tx);
    let mut st = shared.lock();
    let t0 = Instant::now();
    st.reg.reconcile([B]);
    st.reg
        .claim(
            B,
            "a".into(),
            "p".into(),
            ReadPolicy::Private,
            Duration::from_secs(60),
            [1; 16],
            t0,
        )
        .unwrap();
    st.lease_changed(B, t0);
    st.ring(B, t0).push(b"secret");
    let later = t0 + Duration::from_secs(60);
    assert_eq!(st.ring(B, later).read(0), (6, vec![]));
}

#[tokio::test]
async fn detach_and_unplug_end_long_poll() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let poll = || {
        let (app, uri) = (d.app.clone(), format!("/boards/{B}/serial?wait_ms=20000"));
        tokio::spawn(async move {
            let req = Request::get(uri).body(Body::empty()).unwrap();
            app.oneshot(req).await.unwrap().status()
        })
    };
    let ended = |p| async { tokio::time::timeout(Duration::from_secs(2), p).await };

    let p = poll();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let detach = format!("/boards/{B}/detach");
    assert_eq!(
        d.call(Method::POST, &detach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(ended(p).await.unwrap().unwrap(), StatusCode::CONFLICT);

    let attach = format!("/boards/{B}/attach");
    assert_eq!(
        d.call(Method::POST, &attach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    d.wait_state(B, "attached").await;
    let p = poll();
    tokio::time::sleep(Duration::from_millis(50)).await;
    d.fake.world().devices.clear();
    assert_eq!(ended(p).await.unwrap().unwrap(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn shutdown_ends_long_poll_and_refuses_new_commands() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let (app, uri) = (d.app.clone(), format!("/boards/{B}/serial?wait_ms=20000"));
    let poll = tokio::spawn(async move {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        app.oneshot(req).await.unwrap().status()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    d.shared.shutdown.send_replace(true);
    let status = tokio::time::timeout(Duration::from_secs(2), poll)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("shutting_down"))
    );
}
