//! Clients waiting in line for a board.

use super::*;

#[tokio::test]
async fn line_is_served_in_order_and_not_jumped() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut first = d.wait("first", 1, None, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    let mut third = d.wait("third", 60, None, 3).await;

    d.c.release(B, &t).await.unwrap();
    // The old holder does not get the board back.
    let e = api(d.claim("holder", ReadPolicy::Public, 60).await.unwrap_err());
    assert_eq!(e.code, "busy");

    // After a release.
    let t = turn(&mut first).await.unwrap();
    d.c.renew(B, &t, 1).await.unwrap();
    assert_eq!(d.holder().await.unwrap(), "first");
    // After an expiry, with nobody asking: `first` is not renewed again.
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();
    assert_eq!(d.holder().await.unwrap(), "second");
    d.c.release(B, &t).await.unwrap();
    turn(&mut third).await.unwrap();
}

#[tokio::test]
async fn free_board_with_a_line_is_busy() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut line = d.wait("first", 60, None, 1).await;
    // Unplugged, so that `first` cannot take it, and back in one step of discovery.
    d.unplug().await;
    d.c.release(B, &t).await.unwrap();
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    let e = loop {
        let e = api(d.claim("jumper", ReadPolicy::Public, 60).await.unwrap_err());
        if !["absent", "hardware"].contains(&e.code.as_str()) {
            break e;
        }
    };
    assert_eq!(e.code, "busy");
    turn(&mut line).await.unwrap();
}

#[tokio::test]
async fn line_waits_for_a_running_operation() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 1).await.unwrap();
    d.fake.world().hold = true;
    let c = d.c.clone();
    let reset = tokio::spawn(async move { c.reset(B, &t).await });
    until(|| async { d.fake.world().started == 1 }).await;
    let mut line = d.wait("first", 60, None, 1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    // The lease has run out, the reset still runs.
    still_waiting(&mut line).await;
    assert_eq!(d.holder().await.unwrap(), "holder");
    d.fake.world().hold = false;
    turn(&mut line).await.unwrap();
    reset.await.unwrap().unwrap();
}

#[tokio::test]
async fn wait_limit_ends_as_busy() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let begun = tokio::time::Instant::now();
    let mut line = d.wait("first", 60, Some(1), 1).await;
    let e = turn(&mut line).await.unwrap_err();
    assert!(begun.elapsed() >= Duration::from_secs(1));
    assert_eq!(
        (e.code.as_str(), e.lease.unwrap().holder),
        ("busy", "holder".into())
    );
    // It has left the line.
    d.c.release(B, &t).await.unwrap();
    let t = d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();

    // The same code if the board is unplugged by then.
    let mut line = d.wait("first", 60, Some(1), 1).await;
    d.unplug().await;
    let e = turn(&mut line).await.unwrap_err();
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("busy", format!("board {B} not present").as_str())
    );
    d.c.release(B, &t).await.unwrap();
}

#[tokio::test]
async fn flash_that_wrote_nothing_disturbs_no_other_client() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut line = d.wait("first", 60, None, 1).await;
    // As `stw monitor` reads.
    let c = d.c.clone();
    let monitor = tokio::spawn(async move { c.read_serial(B, None, 0, 20_000).await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    d.fake.world().fail_before_write = Some("broken".into());
    let e = api(d.c.flash(B, &t, &image()).await.unwrap_err());
    assert_eq!(e.message, "nothing written, board restarted: broken");
    still_waiting(&mut line).await;
    assert!(!monitor.is_finished(), "{:?}", monitor.await);
    d.fake.world().input.extend(b"old app\n");
    assert_eq!(monitor.await.unwrap().unwrap().data, b"old app\n");
    assert_eq!(d.holder().await.unwrap(), "holder");

    d.c.release(B, &t).await.unwrap();
    turn(&mut line).await.unwrap();
    assert_eq!(d.fake.world().attaches, 1);
}

#[tokio::test]
async fn disconnect_leaves_the_line() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let first = d.wait("first", 60, None, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    drop(first);
    // Only `second` is left in front of `third`.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let third = d.wait("third", 60, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();
    drop(third);
    tokio::time::sleep(Duration::from_millis(200)).await;
    d.c.release(B, &t).await.unwrap();
    d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn disconnect_at_the_grant_releases_the_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    // `gone` never reads its grant.
    let gone = d.wait("gone", 600, None, 1).await;
    let mut next = d.wait("next", 600, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    until(|| async { d.holder().await.as_deref() == Some("gone") }).await;
    drop(gone);
    let t = turn(&mut next).await.unwrap();
    // Confirmed by a renew: the lease outlives the connection.
    d.c.renew(B, &t, 600).await.unwrap();
    drop(next);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(d.holder().await.unwrap(), "next");
    d.c.release(B, &t).await.unwrap();

    // The same for a board that was free at once.
    let mut line = d.try_wait("gone", 600, None).await.unwrap();
    turn(&mut line).await.unwrap();
    drop(line);
    until(|| async { d.holder().await.is_none() }).await;
}

#[tokio::test]
async fn wait_refuses_at_once_what_cannot_work() {
    let d = start(&[(B, 1, Behaviour::Unsupported)], true);
    let code = |r: Result<Line, Error>| api(r.err().unwrap()).code;
    until(|| async {
        let b = d.board(B).await;
        b.is_some_and(|b| b.state == proto::BoardState::Unsupported)
    })
    .await;
    assert_eq!(code(d.try_wait("a", 60, None).await), "unsupported");

    let d = start(&[], true);
    assert_eq!(code(d.try_wait("a", 60, None).await), "absent");

    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    assert_eq!(code(d.try_wait("a", 601, None).await), "invalid_ttl");
}

#[tokio::test]
async fn unplug_keeps_the_line_and_detach_ends_it() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut first = d.wait("first", 60, None, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    d.unplug().await;
    d.c.release(B, &t).await.unwrap();
    still_waiting(&mut first).await;
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    let t = turn(&mut first).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();

    // A detach right after a release does not take the board from the next in line.
    d.c.release(B, &t).await.unwrap();
    assert_eq!(api(d.c.detach(B).await.unwrap_err()).code, "busy");
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();

    // Replugged, but another process holds it: a detach ends the wait.
    d.unplug().await;
    d.fake.world().devices = vec![(B.into(), 3, Behaviour::Held)];
    until(|| async {
        let b = d.board(B).await;
        b.is_some_and(|b| b.state == proto::BoardState::HeldElsewhere)
    })
    .await;
    // It is connected and in use, so joining works: under a lease, and behind a line.
    let mut third = d.wait("third", 60, None, 1).await;
    d.c.release(B, &t).await.unwrap();
    let mut fourth = d.wait("fourth", 60, None, 2).await;
    still_waiting(&mut third).await;
    d.c.detach(B).await.unwrap();
    for line in [&mut third, &mut fourth] {
        let e = turn(line).await.unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("detached", "board is detached, attach it first")
        );
    }
}

#[tokio::test]
async fn shutdown_ends_a_wait_but_not_a_flash() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    d.fake.world().hold = true;
    let c = d.c.clone();
    let flash = tokio::spawn(async move { c.flash(B, &t, &image()).await });
    until(|| async { d.fake.world().started == 1 }).await;
    let mut line = d.wait("first", 60, None, 1).await;
    let _ = d.stop.take().unwrap().send(());
    let e = turn(&mut line).await.unwrap_err();
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("shutting_down", "daemon is shutting down")
    );
    assert!(!flash.is_finished() && !d.served.is_finished());
    d.fake.world().hold = false;
    flash.await.unwrap().unwrap();
    let served = tokio::time::timeout(DEADLINE, &mut d.served).await;
    served.unwrap().unwrap().unwrap();
    assert!(d.fake.world().log.contains(&"flash /fw/app.elf".into()));
}
