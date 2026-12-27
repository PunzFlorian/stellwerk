//! The client against the daemon: leases, flash, serial reads and errors.

use super::*;

/// Read serial output from `since` until `want` has arrived; returns where it ends.
async fn read_until(c: &Client, token: Option<&str>, mut since: u64, want: &[u8]) -> u64 {
    let mut got = Vec::new();
    let end = tokio::time::Instant::now() + DEADLINE;
    while !got.windows(want.len()).any(|w| w == want) {
        assert!(tokio::time::Instant::now() < end, "serial: got {got:?}");
        let s = c.read_serial(B, token, since, 1000).await.unwrap();
        got.extend(s.data);
        since = s.next;
    }
    since
}

#[tokio::test]
async fn claim_flash_read_release() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    let lease = d.board(B).await.unwrap().lease.unwrap();
    assert_eq!(
        (lease.holder.as_str(), lease.purpose.as_str(), lease.read),
        ("agent-1", "agent-1 testing", ReadPolicy::Public)
    );

    d.c.flash(B, &t, &image()).await.unwrap();
    d.c.reset(B, &t).await.unwrap();
    d.c.write_serial(B, &t, b"help\n".to_vec()).await.unwrap();
    assert_eq!(
        d.fake.world().log,
        ["flash /fw/app.elf", "reset", "write help\n"]
    );

    d.fake.world().input.extend(b"boot ok\n");
    let next = read_until(&d.c, Some(&t), 0, b"boot ok\n").await;
    // A public lease lets anyone read, without a token.
    assert_eq!(read_until(&d.c, None, 0, b"boot ok\n").await, next);

    d.c.release(B, &t).await.unwrap();
    assert!(d.board(B).await.unwrap().lease.is_none());
    d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn busy_names_holder_and_purpose() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.claim("alice", ReadPolicy::Private, 600).await.unwrap();
    let e = api(d.claim("bob", ReadPolicy::Public, 60).await.unwrap_err());
    assert_eq!(e.code, "busy");
    let lease = e.lease.unwrap();
    assert_eq!(
        (lease.holder.as_str(), lease.purpose.as_str()),
        ("alice", "alice testing")
    );
    assert!(
        e.message
            .starts_with("busy, held by alice (alice testing, private read, expires in "),
        "{}",
        e.message
    );
    // A private lease keeps its output from everyone else.
    let e = api(d.c.read_serial(B, None, 0, 0).await.unwrap_err());
    assert_eq!(e.code, "busy");
}

#[tokio::test]
async fn control_characters_in_a_claim_become_spaces() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let req = proto::ClaimRequest {
        holder: "al\x1b[31mice".into(),
        purpose: "fix\nAA:02\tä".into(),
        read: ReadPolicy::Public,
        ttl_secs: 60,
    };
    d.c.claim(B, &req).await.unwrap();
    let lease = d.board(B).await.unwrap().lease.unwrap();
    assert_eq!(
        (lease.holder.as_str(), lease.purpose.as_str()),
        ("al [31mice", "fix AA:02 ä")
    );
}

#[tokio::test]
async fn wrong_and_stale_tokens_are_refused() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    let wrong = "00".repeat(16);
    let not_held = |e: Error| {
        let e = api(e);
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("not_held", "no live lease for this token")
        );
    };
    not_held(d.c.reset(B, &wrong).await.unwrap_err());
    not_held(d.c.renew(B, &wrong, 60).await.unwrap_err());
    not_held(d.c.release(B, &wrong).await.unwrap_err());

    d.c.release(B, &t).await.unwrap();
    not_held(d.c.renew(B, &t, 60).await.unwrap_err());
    not_held(d.c.flash(B, &t, &image()).await.unwrap_err());
    not_held(d.c.write_serial(B, &t, b"x".to_vec()).await.unwrap_err());
    not_held(d.c.release(B, &t).await.unwrap_err());
    // The stale token stays dead after someone else claims.
    d.claim("agent-2", ReadPolicy::Private, 600).await.unwrap();
    not_held(d.c.renew(B, &t, 60).await.unwrap_err());
    not_held(d.c.reset(B, &t).await.unwrap_err());
    not_held(d.c.flash(B, &t, &image()).await.unwrap_err());
    not_held(d.c.write_serial(B, &t, b"x".to_vec()).await.unwrap_err());
    not_held(d.c.read_serial(B, Some(&t), 0, 0).await.unwrap_err());
    // Nothing reached the board but the private claim's input flush.
    assert!(d.fake.world().log.iter().all(|e| e == "clear input"));
}

#[tokio::test]
async fn lease_expires_and_flash_needs_a_minute() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 30).await.unwrap();
    let e = api(d.c.flash(B, &t, &image()).await.unwrap_err());
    assert_eq!(e.code, "lease_expiring");
    let n = e
        .message
        .strip_prefix("lease expires in ")
        .and_then(|m| m.strip_suffix("s, renew first"))
        .unwrap_or_else(|| panic!("{}", e.message));
    assert!(n.parse::<u64>().unwrap() <= 30);
    d.c.renew(B, &t, 120).await.unwrap();
    d.c.flash(B, &t, &image()).await.unwrap();

    // Renew never shortens: a 1 s renew leaves the flash's 120 s.
    let left = d.c.renew(B, &t, 1).await.unwrap().expires_in_secs;
    assert!(left > 60, "{left}");
    d.c.release(B, &t).await.unwrap();

    // The API's shortest lease is 1 s; nothing renews this one.
    let t = d.claim("agent-1", ReadPolicy::Private, 1).await.unwrap();
    until(|| async { d.board(B).await.unwrap().lease.is_none() }).await;
    let e = api(d.c.reset(B, &t).await.unwrap_err());
    assert_eq!(e.message, "no live lease for this token");
    // Output under the expired private lease is not shown to the next reader.
    d.c.read_serial(B, None, 0, 0).await.unwrap();
    d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn held_elsewhere_is_explained() {
    let d = start(&[(B, 1, Behaviour::Held)], true);
    until(|| async {
        d.board(B)
            .await
            .is_some_and(|b| b.state == proto::BoardState::HeldElsewhere)
    })
    .await;
    let e = api(d
        .claim("agent-1", ReadPolicy::Public, 60)
        .await
        .unwrap_err());
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("held_elsewhere", "board is held by another process")
    );
    // The other process lets go: the daemon attaches it.
    d.fake.world().devices[0].2 = Behaviour::Ok;
    d.wait_attached(B).await;
    d.claim("agent-1", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn unplug_ends_a_waiting_read() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let c = d.c.clone();
    let poll = tokio::spawn(async move { c.read_serial(B, None, 0, 20_000).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!poll.is_finished(), "the read should wait for output");
    d.fake.world().devices.clear();
    let r = tokio::time::timeout(DEADLINE, poll).await.unwrap().unwrap();
    let e = api(r.unwrap_err());
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("absent", format!("board {B} not present").as_str())
    );
    assert!(d.board(B).await.is_none());
}

#[tokio::test]
async fn shutdown_ends_a_waiting_read_then_daemon_is_unreachable() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    let c = d.c.clone();
    let poll = tokio::spawn(async move { c.read_serial(B, None, 0, 20_000).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!poll.is_finished(), "the read should wait for output");
    d.shutdown().await;
    // The waiting read ends with what there is: nothing.
    let r = tokio::time::timeout(DEADLINE, poll).await.unwrap().unwrap();
    assert!(r.unwrap().data.is_empty());
    assert_eq!(d.fake.world().log.last().unwrap(), "released");

    let e = d.c.reset(B, &t).await.unwrap_err();
    assert!(matches!(&e, Error::Unreachable(p) if *p == d.path), "{e:?}");
    let want = format!(
        "stellwerkd not reachable at {} (is it running? set STELLWERK_SOCKET to use another socket)",
        d.path.display()
    );
    assert_eq!(e.to_string(), want);
}

#[tokio::test]
async fn disconnect_drops_a_queued_command_and_stops_a_write() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    d.fake.world().hold = true;
    let write = |data: &'static [u8]| {
        let (c, t) = (d.c.clone(), t.clone());
        tokio::spawn(async move { c.write_serial(B, &t, data.to_vec()).await })
    };
    let running = write(b"running");
    until(|| async { d.fake.world().started == 1 }).await;
    let queued = write(b"queued");
    // Nothing shows that the daemon has queued it, so give it a moment.
    tokio::time::sleep(Duration::from_millis(200)).await;
    queued.abort();
    tokio::time::sleep(Duration::from_millis(200)).await;
    running.abort();
    // `hold` is still set: only the disconnect can have ended the write.
    until(|| async { d.c.release(B, &t).await.is_ok() }).await;
    d.fake.world().hold = false;

    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    d.c.reset(B, &t).await.unwrap();
    assert_eq!(d.fake.world().started, 2);
    assert!(!d.fake.world().log.iter().any(|l| l.starts_with("write")));
}
