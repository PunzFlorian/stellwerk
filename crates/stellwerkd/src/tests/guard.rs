//! Guards: what they refuse, what they leave alone, and that every one of them ends.

use std::time::Instant;

use axum::body::BodyDataStream;
use futures_lite::StreamExt;

use super::*;

const BUSY: &str = "busy, guarded by updater (firmware update), for at most 600 s";
const GUARDED: &str =
    "flash, reset and serial input are blocked by updater (firmware update), for at most 600 s";

impl Daemon {
    /// Begin a guard. Ok: the lease it goes over, and the open answer; dropping that closes
    /// the connection. Err: the answer.
    async fn guard(&self) -> Result<(Value, BodyDataStream), Value> {
        guard(self.app.clone()).await
    }

    async fn code(&self, method: Method, op: &str, token: Option<&str>) -> Value {
        let uri = format!("/boards/{B}/{op}");
        self.json(method, &uri, token, None).await.1["code"].clone()
    }
}

async fn guard(app: Router) -> Result<(Value, BodyDataStream), Value> {
    let body = json!({"name": "updater", "purpose": "firmware\nupdate"});
    let req = Request::post(format!("/boards/{B}/guard"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let answer = app.oneshot(req).await.unwrap();
    let ok = answer.status() == StatusCode::OK;
    let mut lines = answer.into_body().into_data_stream();
    let first = lines.next().await.unwrap().unwrap();
    let mut first: Value = serde_json::from_slice(&first).unwrap();
    match ok {
        true => Ok((first["lease"].take(), lines)),
        false => Err(first),
    }
}

#[tokio::test]
async fn guard_refuses_flash_reset_input_claim_and_detach_but_the_lease_goes_on() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 60).await;
    let (lease, open) = d.guard().await.unwrap();
    assert_eq!(lease["holder"], "agent-1");

    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(v, json!({"code": "guarded", "message": GUARDED}));
    let reset = format!("/boards/{B}/reset");
    let (_, v) = d.json(Method::POST, &reset, Some(&token), None).await;
    assert_eq!(v, json!({"code": "guarded", "message": GUARDED}));
    // No program has the port open, so only the guard refuses this.
    assert_eq!(
        d.code(Method::POST, "serial", Some(&token)).await,
        "guarded"
    );
    // Who has no lease learns that first.
    assert_eq!(d.flash(Some(&"0".repeat(32))).await.1["code"], "not_held");
    let detach = format!("/boards/{B}/detach");
    let (_, v) = d.json(Method::POST, &detach, None, None).await;
    assert_eq!((&v["code"], &v["message"]), (&json!("busy"), &json!(BUSY)));
    assert_eq!(v["lease"]["holder"], "agent-1");
    assert_eq!(d.claim_code().await, "busy");

    d.feed(b"output");
    let serial = format!("/boards/{B}/serial?wait_ms=5000");
    assert_eq!(d.call(Method::GET, &serial, None, None).await.2, b"output");
    let (uri, ttl) = (format!("/boards/{B}/lease"), json!({"ttl_secs": 600}));
    let (s, _) = d.json(Method::PUT, &uri, Some(&token), Some(ttl)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(d.release(&token).await.0, StatusCode::NO_CONTENT);

    // Free, but still guarded.
    let claim = json!({"holder": "a", "purpose": "p", "ttl_secs": 60});
    let (_, v) = d.json(Method::POST, &uri, None, Some(claim)).await;
    assert_eq!(v, json!({"code": "busy", "message": BUSY}));
    assert_eq!(d.code(Method::POST, "detach", None).await, "busy");
    assert!(d.fake.world().log.is_empty());

    drop(open);
    let token = d.claim("public", 600).await;
    d.reset_works(&token).await;
    assert_eq!(
        d.code(Method::POST, "serial", Some(&token)).await,
        Value::Null
    );
    assert_eq!(d.flash(Some(&token)).await.0, StatusCode::NO_CONTENT);
    d.release(&token).await;
    assert_eq!(d.code(Method::POST, "detach", None).await, Value::Null);
}

#[tokio::test]
async fn guard_is_refused_when_it_cannot_protect() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("private", 600).await;
    let e = d.guard().await.unwrap_err();
    assert_eq!(
        (&e["code"], &e["lease"]["read"]),
        (&json!("busy"), &json!("private"))
    );
    d.release(&token).await;

    let token = d.claim("public", 600).await;
    for op in ["flash", "reset"] {
        let running = d.hold(op, &token).await;
        assert_eq!(d.guard().await.unwrap_err()["code"], "running", "{op}");
        d.fake.world().hold = false;
        assert_eq!(running.await.unwrap(), StatusCode::NO_CONTENT, "{op}");
    }

    let first = d.guard().await.unwrap();
    let e = d.guard().await.unwrap_err();
    assert_eq!((&e["code"], &e["message"]), (&json!("busy"), &json!(BUSY)));
    drop(first);
    let _open = d.guard().await.unwrap();

    let d = start(&[], true);
    assert_eq!(d.guard().await.unwrap_err()["code"], "absent");
    let d = start(&[(B, 1, Behaviour::Ok)], false);
    d.wait_state(B, "detached").await;
    assert_eq!(d.guard().await.unwrap_err()["code"], "detached");
    d.shared.shutdown.send_replace(true);
    assert_eq!(d.guard().await.unwrap_err()["code"], "shutting_down");
}

/// A program that begins the next guard at once does not get ahead of the line.
#[tokio::test]
async fn guard_on_a_free_board_leaves_the_turn_to_the_line() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let next = stellwerk_core::Token::from_bytes([1; 16]);
    d.shared.lock().lines.insert(B.into(), [next].into());
    // The board is not free, so this takes nobody's turn.
    let open = d.guard().await.unwrap();
    d.release(&token).await;
    drop(open);
    let line = "busy, others are waiting in line for it";
    let e = d.guard().await.unwrap_err();
    assert_eq!(e, json!({"code": "busy", "message": line}));
    d.shared.lock().lines.clear();
    let _open = d.guard().await.unwrap();
}

/// Neither one that has read its files when the guard begins, nor one behind it.
#[tokio::test]
async fn queued_flash_is_refused_when_its_turn_comes() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().hold_image = true;
    let guard = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let open = d.guard().await.unwrap();
        d.fake.world().hold_image = false;
        open
    };
    let (one, two, _open) = tokio::join!(d.flash(Some(&token)), d.flash(Some(&token)), guard);
    assert_eq!(
        (&one.1["code"], &two.1["code"]),
        (&json!("guarded"), &json!("guarded"))
    );
    assert!(d.fake.world().log.is_empty());
}

#[tokio::test]
async fn guard_ends_at_its_limit() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;

    // The clock of the runtime jumps ahead as soon as everything waits.
    let (_, mut open) = d.guard().await.unwrap();
    tokio::time::pause();
    let before = tokio::time::Instant::now();
    assert!(open.next().await.is_none());
    assert_eq!(before.elapsed().as_secs(), daemon::GUARD_LIMIT.as_secs());
    tokio::time::resume();
    assert!(d.shared.lock().guards.is_empty());

    // Also if nothing ends the answer, as when its client hangs.
    let (_, old) = d.guard().await.unwrap();
    d.shared.lock().guards.get_mut(B).unwrap().ends_at = Instant::now();
    d.reset_works(&token).await;
    // The late end of the old one does not end the next.
    let _open = d.guard().await.unwrap();
    drop(old);
    assert_eq!(d.code(Method::POST, "reset", Some(&token)).await, "guarded");
}

#[tokio::test]
async fn guard_outlasts_a_replug_and_a_panic_and_still_ends() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let (_, open) = d.guard().await.unwrap();
    for attaches in [2, 3] {
        match attaches {
            2 => d.fake.world().devices[0].1 = 2,
            _ => d.fake.world().panic_read = true,
        }
        while d.fake.world().attaches < attaches {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Answered once the new attach is published.
        assert_eq!(d.code(Method::POST, "attach", None).await, Value::Null);
        assert_eq!(d.code(Method::POST, "reset", Some(&token)).await, "guarded");
        assert_eq!(d.claim_code().await, "busy");
    }
    // Unplugged for good.
    d.fake.world().devices.clear();
    d.wait_state(B, "absent").await;
    assert_eq!(d.claim_code().await, "absent");
    drop(open);
    assert!(d.shared.lock().guards.is_empty());
}

/// All at the same moment: a guard, a flash of the holder, and a claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guard_races_with_a_flash_and_a_claim() {
    let d = Arc::new(start(&[(B, 1, Behaviour::Ok)], true));
    d.wait_state(B, "attached").await;
    for i in 0..300 {
        let token = d.claim("public", 600).await;
        let started = d.clone();
        let opening = tokio::spawn(async move {
            let open = guard(started.app.clone()).await;
            // Nothing runs when a guard begins, so nothing may start from here on.
            (open, started.fake.world().started)
        });
        let flash = {
            let (d, token) = (d.clone(), token.clone());
            tokio::spawn(async move { d.flash(Some(&token)).await })
        };
        let (open, started) = opening.await.unwrap();
        let (status, answer) = flash.await.unwrap();
        match &open {
            Ok(_) => assert_eq!(d.fake.world().started, started, "{i}"),
            Err(e) => assert_eq!(e["code"], "running", "{i}"),
        }
        if status != StatusCode::NO_CONTENT {
            assert_eq!(
                (&answer["code"], open.is_ok()),
                (&json!("guarded"), true),
                "{i}"
            );
        }
        drop(open);
        assert_eq!(d.release(&token).await.0, StatusCode::NO_CONTENT);

        let opening = tokio::spawn(guard(d.app.clone()));
        let claim = {
            let d = d.clone();
            tokio::spawn(async move { d.claim_code().await })
        };
        let (open, claim) = (opening.await.unwrap().unwrap(), claim.await.unwrap());
        // The guard went over the claim's lease, or kept it out.
        assert_eq!(open.0["holder"] == "agent-2", claim == "ok", "{i}: {claim}");
        drop(open);
        d.shared.lock().reg = Default::default();
        d.code(Method::POST, "attach", None).await;
    }
}
