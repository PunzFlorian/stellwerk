//! An MCP session waiting in line: its place, its turn, and how it loses them.

use super::*;

fn claim_waiting() -> serde_json::Value {
    json!({"board": B, "purpose": "test fix", "wait": true})
}

/// An MCP server that holds a board for `turn_secs` when its turn has come.
async fn mcp_with_turn(d: &Daemon, turn_secs: u64) -> McpClient {
    let mut s = mcp::Server::new(d.c.clone(), Config::default(), "me", mcp::IDLE);
    s.turn_secs = turn_secs;
    McpClient::serve(s).await
}

/// claim_board, waiting in line at `place`; returns the wait id.
async fn mcp_wait(m: &mut McpClient, place: usize) -> String {
    let r = m.call("claim_board", claim_waiting()).await.unwrap();
    assert_eq!(r["waiting"]["place"], place, "{r}");
    r["waiting"]["wait"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn mcp_waits_in_line_and_takes_its_turn() {
    const OTHER: &str = "02:00:00:00:00:02";
    let d = start(&[(B, 1, Behaviour::Ok), (OTHER, 2, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.wait_attached(OTHER).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 2).await;

    // Two calls at once share one place.
    let [a, b] = m.call_twice("claim_board", claim_waiting()).await;
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a["waiting"]["wait"], b["waiting"]["wait"]);
    assert_eq!(a["waiting"]["busy"]["lease"]["holder"], "holder");
    let next = a["next"].as_str().unwrap();
    assert!(next.contains("held for you for 2 s: call claim_board to take it, or release_board if you no longer need it. release_board also leaves the line"), "{next}");
    let wait = a["waiting"]["wait"].as_str().unwrap();
    let mut second = d.wait("second", 60, None, 2).await;
    // Asking again, also without `wait`, neither loses nor doubles the place.
    assert_eq!(mcp_wait(&mut m, 1).await, wait);
    let plain = json!({"board": B, "purpose": "x"});
    let r = m.call("claim_board", plain).await.unwrap();
    assert_eq!(r["waiting"]["wait"], wait);
    let state = d.wait_state(wait).await.unwrap();
    assert!(
        matches!(&state, WaitState::Waiting { place: 1, busy } if busy.code == "busy"),
        "{state:?}"
    );
    // Waiting blocks nothing else.
    let e = m.call("reset", json!({"board": B})).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");
    let other = json!({"board": OTHER, "purpose": "x"});
    m.call("claim_board", other).await.unwrap();

    d.c.release(B, &t).await.unwrap();
    let text = tokio::time::timeout(DEADLINE, crate::wait(&d.c, wait, &Config::default())).await;
    let text = text.unwrap().unwrap();
    assert!(
        text.starts_with(&format!("{B} is held for you for ")),
        "{text}"
    );
    assert!(
        text.ends_with(
            " s: call claim_board to take it, or release_board if you no longer need it"
        )
    );
    let r = m.call("claim_board", claim_waiting()).await.unwrap();
    assert_eq!(r["lease"]["purpose"], "test fix");
    // Taken, the lease outlasts the turn, and a late `stw wait` still finds it.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    m.call("reset", json!({"board": B})).await.unwrap();
    d.until_granted(wait).await;

    m.call("release_board", json!({"board": B})).await.unwrap();
    turn(&mut second).await.unwrap();
    let gone = || async { d.wait_state(wait).await.is_err_and(|e| e.code == "no_wait") };
    until(gone).await;
    m.close().await;
}

#[tokio::test]
async fn mcp_turn_not_taken_goes_to_the_next() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 1).await;
    let wait = mcp_wait(&mut m, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();

    let e = crate::wait(&d.c, &wait, &Config::default())
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), format!("your turn on {B} has passed"));
    let e = m.call("claim_board", claim_waiting()).await.unwrap_err();
    let msg = format!("your turn on {B} has passed; claim_board again to join the line");
    assert_eq!(
        (&e["code"], &e["message"]),
        (&json!("turn_passed"), &json!(msg))
    );
    // Said once; the next call joins at the back.
    let _third = d.wait("third", 60, None, 1).await;
    assert_ne!(mcp_wait(&mut m, 2).await, wait);
    m.close().await;
}

#[tokio::test]
async fn mcp_release_gives_up_the_place_or_the_turn() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 120).await;
    let b = json!({"board": B});

    let wait = mcp_wait(&mut m, 1).await;
    m.call("release_board", b.clone()).await.unwrap();
    // Gone when the answer comes, so a new claim does not meet its own old place.
    assert_eq!(d.wait_state(&wait).await.unwrap_err().code, "no_wait");
    let e = m.call("release_board", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");

    // The turn would last 2 minutes; the next in line does not wait for that.
    let wait = mcp_wait(&mut m, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    d.until_granted(&wait).await;
    still_waiting(&mut second).await;
    m.call("release_board", b).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(2), turn(&mut second)).await;
    let t = next.expect("not at once").unwrap();

    // Nobody else waits: free when the answer comes.
    let wait = mcp_wait(&mut m, 1).await;
    d.c.release(B, &t).await.unwrap();
    d.until_granted(&wait).await;
    m.call("release_board", json!({"board": B})).await.unwrap();
    d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    m.close().await;
}

#[tokio::test]
async fn mcp_session_end_gives_up_the_place_and_the_turn() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 120).await;
    let first = mcp_wait(&mut m, 1).await;
    let mut n = mcp_with_turn(&d, 120).await;
    let second = mcp_wait(&mut n, 2).await;
    m.close().await;
    let next = || async {
        matches!(
            d.wait_state(&second).await,
            Ok(WaitState::Waiting { place: 1, .. })
        )
    };
    until(next).await;
    assert_eq!(d.wait_state(&first).await.unwrap_err().code, "no_wait");

    d.c.release(B, &t).await.unwrap();
    d.until_granted(&second).await;
    n.close().await;
    until(|| async { d.holder().await.is_none() }).await;
}

#[tokio::test]
async fn mcp_reports_a_lost_place_once() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 120).await;
    let wait = mcp_wait(&mut m, 1).await;

    // An unplugged board keeps the place, and then the turn.
    d.unplug().await;
    d.c.release(B, &t).await.unwrap();
    let state = d.wait_state(&wait).await.unwrap();
    assert!(
        matches!(&state, WaitState::Waiting { place: 1, busy } if busy.code == "absent"),
        "{state:?}"
    );
    assert_eq!(mcp_wait(&mut m, 1).await, wait);
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    d.until_granted(&wait).await;
    d.unplug().await;
    d.until_granted(&wait).await;
    m.call("release_board", json!({"board": B})).await.unwrap();
    until(|| async { d.holder().await.is_none() }).await;

    // A detach ends the wait; so does a daemon restart.
    let lost = |e: serde_json::Value, why: &str| {
        let msg = format!("your place in line for {B} is gone: {why}; claim_board again");
        assert_eq!(
            (&e["code"], &e["message"]),
            (&json!("wait_lost"), &json!(msg))
        );
    };
    d.fake.world().devices = vec![(B.into(), 3, Behaviour::Ok)];
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    mcp_wait(&mut m, 1).await;
    d.unplug().await;
    d.fake.world().devices = vec![(B.into(), 4, Behaviour::Held)];
    d.c.release(B, &t).await.unwrap();
    until(|| async { d.c.detach(B).await.is_ok() }).await;
    let e = loop {
        match m.call("claim_board", claim_waiting()).await {
            Ok(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => break e,
        }
    };
    lost(e, "board is detached, attach it first");
    let e = m.call("claim_board", claim_waiting()).await.unwrap_err();
    assert_eq!(e["code"], "detached");

    d.fake.world().devices = vec![(B.into(), 5, Behaviour::Ok)];
    d.wait_attached(B).await;
    d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    mcp_wait(&mut m, 1).await;
    d.restart().await;
    let e = m.call("claim_board", claim_waiting()).await.unwrap_err();
    lost(e, "daemon is shutting down");
    m.call("claim_board", claim_waiting()).await.unwrap();
    m.close().await;
}
