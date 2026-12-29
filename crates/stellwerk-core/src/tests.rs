use super::*;

const B: &str = "02:00:00:00:00:01";
const TTL: Duration = Duration::from_secs(600);

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn reg() -> (Registry, Instant) {
    let mut r = Registry::new();
    r.reconcile([B]);
    (r, Instant::now())
}

fn claim(r: &mut Registry, who: &str, read: ReadPolicy, secret: u8, now: Instant) -> Token {
    r.claim(
        B,
        who.into(),
        "flash test".into(),
        read,
        TTL,
        [secret; 16],
        now,
    )
    .unwrap()
}

fn busy_holder(e: LeaseError) -> String {
    match e {
        LeaseError::Busy(l) => l.holder,
        other => panic!("expected Busy, got {other:?}"),
    }
}

#[test]
fn claim_free_board_returns_token() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    assert_eq!(r.check(B, Some(&tok), t0).map(drop), Ok(()));
}

#[test]
fn claim_held_board_is_busy_with_info() {
    let (mut r, t0) = reg();
    claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    let err = r
        .claim(
            B,
            "b".into(),
            "x".into(),
            ReadPolicy::Public,
            TTL,
            [2; 16],
            t0 + secs(10),
        )
        .unwrap_err();
    assert_eq!(
        err,
        LeaseError::Busy(LeaseInfo {
            holder: "a".into(),
            purpose: "flash test".into(),
            read: ReadPolicy::Public,
            expires_in: secs(590),
        })
    );
}

#[test]
fn busy_display_format() {
    let (mut r, t0) = reg();
    claim(&mut r, "agent-1", ReadPolicy::Public, 1, t0);
    let err = r.check(B, None, t0 + secs(100)).map(drop).unwrap_err();
    assert_eq!(
        err.to_string(),
        "busy, held by agent-1 (flash test, expires in 500s)"
    );

    let (mut r, t0) = reg();
    claim(&mut r, "agent-1", ReadPolicy::Private, 1, t0);
    let err = r.can_read(B, None, t0 + secs(100)).unwrap_err();
    assert_eq!(
        err.to_string(),
        "busy, held by agent-1 (flash test, private read, expires in 500s)"
    );
}

#[test]
fn check_without_token_on_held_board_is_busy() {
    let (mut r, t0) = reg();
    claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    assert_eq!(
        busy_holder(r.check(B, None, t0).map(drop).unwrap_err()),
        "a"
    );
}

#[test]
fn check_without_token_on_free_board_is_not_held() {
    let (r, t0) = reg();
    assert_eq!(r.check(B, None, t0).map(drop), Err(LeaseError::NotHeld));
}

#[test]
fn expired_at_exact_deadline() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    assert_eq!(r.check(B, Some(&tok), t0 + TTL - secs(1)).map(drop), Ok(()));
    assert_eq!(
        r.check(B, Some(&tok), t0 + TTL).map(drop),
        Err(LeaseError::NotHeld)
    );
}

#[test]
fn claim_after_expiry_succeeds() {
    let (mut r, t0) = reg();
    claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    let tok = claim(&mut r, "b", ReadPolicy::Public, 2, t0 + TTL);
    assert_eq!(r.check(B, Some(&tok), t0 + TTL).map(drop), Ok(()));
}

#[test]
fn stale_token_after_reclaim_refused() {
    let (mut r, t0) = reg();
    let old = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    claim(&mut r, "b", ReadPolicy::Public, 2, t0 + TTL);
    assert_eq!(r.check(B, Some(&old), t0 + TTL), Err(LeaseError::NotHeld));
}

#[test]
fn stale_renew_release_leave_new_lease_intact() {
    let (mut r, t0) = reg();
    let old = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    let new = claim(&mut r, "b", ReadPolicy::Public, 2, t0 + TTL);
    let t = t0 + TTL + secs(1);
    assert!(r.renew(B, &old, TTL, t).is_err());
    assert!(r.release(B, &old, t).is_err());
    assert_eq!(r.check(B, Some(&new), t).map(drop), Ok(()));
    let info = r.status(B, t).unwrap().lease.unwrap();
    assert_eq!(info.expires_in, TTL - secs(1));
}

#[test]
fn released_token_refused() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.release(B, &tok, t0).unwrap();
    assert_eq!(
        r.check(B, Some(&tok), t0).map(drop),
        Err(LeaseError::NotHeld)
    );
    assert_eq!(r.status(B, t0).unwrap().lease, None);
}

#[test]
fn renew_extends_from_now() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.renew(B, &tok, TTL, t0 + secs(500)).unwrap();
    assert_eq!(r.check(B, Some(&tok), t0 + secs(1099)), Ok(secs(1)));
    assert_eq!(
        r.check(B, Some(&tok), t0 + secs(1100)),
        Err(LeaseError::NotHeld)
    );
}

#[test]
fn renew_never_shortens() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.renew(B, &tok, secs(60), t0 + secs(100)).unwrap();
    assert_eq!(r.check(B, Some(&tok), t0 + secs(100)), Ok(secs(500)));
}

#[test]
fn check_returns_time_left() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    assert_eq!(r.check(B, Some(&tok), t0 + secs(560)), Ok(secs(40)));
}

#[test]
fn reconcile_sets_present_from_held_set() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.reconcile(["00:00"]);
    assert_eq!(r.check(B, Some(&tok), t0), Err(LeaseError::Absent));
    assert!(r.status("00:00", t0).unwrap().present);
    r.reconcile([B]);
    assert!(r.check(B, Some(&tok), t0).is_ok());
    assert_eq!(r.status("00:00", t0), None);
}

#[test]
fn renew_after_expiry_not_held() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    assert_eq!(r.renew(B, &tok, TTL, t0 + TTL), Err(LeaseError::NotHeld));
    assert_eq!(
        r.check(B, Some(&tok), t0 + TTL).map(drop),
        Err(LeaseError::NotHeld)
    );
}

#[test]
fn invalid_ttl_rejected() {
    let (mut r, t0) = reg();
    for ttl in [Duration::ZERO, MAX_TTL + secs(1), Duration::MAX] {
        let err = r
            .claim(
                B,
                "a".into(),
                "x".into(),
                ReadPolicy::Public,
                ttl,
                [1; 16],
                t0,
            )
            .unwrap_err();
        assert_eq!(err, LeaseError::InvalidTtl);
    }
    assert_eq!(r.check(B, None, t0).map(drop), Err(LeaseError::NotHeld));

    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    assert_eq!(
        r.renew(B, &tok, Duration::ZERO, t0),
        Err(LeaseError::InvalidTtl)
    );
    assert_eq!(
        r.renew(B, &tok, MAX_TTL + secs(1), t0),
        Err(LeaseError::InvalidTtl)
    );
    assert_eq!(r.check(B, Some(&tok), t0 + secs(599)).map(drop), Ok(()));
}

#[test]
fn stale_token_renew_release_not_held() {
    let (mut r, t0) = reg();
    let old = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.release(B, &old, t0).unwrap();
    claim(&mut r, "b", ReadPolicy::Public, 2, t0);
    assert_eq!(r.renew(B, &old, TTL, t0), Err(LeaseError::NotHeld));
    assert_eq!(r.release(B, &old, t0), Err(LeaseError::NotHeld));
}

#[test]
fn read_unplugged_absent() {
    let (mut r, t0) = reg();
    r.reconcile([]);
    assert_eq!(r.can_read(B, None, t0), Err(LeaseError::Absent));
}

#[test]
fn read_free_board_ok() {
    let (r, t0) = reg();
    assert_eq!(r.can_read(B, None, t0), Ok(()));
}

#[test]
fn read_public_lease_ok_without_token() {
    let (mut r, t0) = reg();
    claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    assert_eq!(r.can_read(B, None, t0), Ok(()));
}

#[test]
fn read_private_lease_refused_for_others_ok_for_holder() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Private, 1, t0);
    assert_eq!(r.can_read(B, Some(&tok), t0), Ok(()));
    assert_eq!(busy_holder(r.can_read(B, None, t0).unwrap_err()), "a");
    let other = Token::from_bytes([9; 16]);
    assert_eq!(r.can_read(B, Some(&other), t0), Err(LeaseError::NotHeld));
}

#[test]
fn private_lease_expiry_reopens_reads() {
    let (mut r, t0) = reg();
    claim(&mut r, "a", ReadPolicy::Private, 1, t0);
    assert_eq!(r.can_read(B, None, t0 + TTL), Ok(()));
}

#[test]
fn claim_absent_board_refused() {
    let (mut r, t0) = reg();
    let unknown = r.claim(
        "nope",
        "a".into(),
        "x".into(),
        ReadPolicy::Public,
        TTL,
        [1; 16],
        t0,
    );
    assert_eq!(unknown, Err(LeaseError::Absent));
    r.reconcile([]);
    let gone = r.claim(
        B,
        "a".into(),
        "x".into(),
        ReadPolicy::Public,
        TTL,
        [1; 16],
        t0,
    );
    assert_eq!(gone, Err(LeaseError::Absent));
}

#[test]
fn unplug_keeps_lease_check_absent() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.reconcile([]);
    assert_eq!(
        r.check(B, Some(&tok), t0).map(drop),
        Err(LeaseError::Absent)
    );
    assert_eq!(r.renew(B, &tok, TTL, t0 + secs(5)), Ok(()));
    let s = r.status(B, t0 + secs(5)).unwrap();
    assert!(!s.present);
    assert_eq!(s.lease.unwrap().holder, "a");
}

#[test]
fn replug_restores_check() {
    let (mut r, t0) = reg();
    let tok = claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.reconcile([]);
    r.reconcile([B]);
    assert_eq!(r.check(B, Some(&tok), t0).map(drop), Ok(()));
}

#[test]
fn gone_unleased_board_dropped_from_list() {
    let (mut r, t0) = reg();
    assert_eq!(r.list(t0).len(), 1);
    r.reconcile([]);
    assert!(r.list(t0).is_empty());
}

#[test]
fn gone_leased_board_dropped_after_expiry() {
    let (mut r, t0) = reg();
    claim(&mut r, "a", ReadPolicy::Public, 1, t0);
    r.reconcile([]);
    assert_eq!(r.list(t0).len(), 1);
    assert!(r.list(t0 + TTL).is_empty());
}

#[test]
fn list_sorted_by_id() {
    let (mut r, t0) = reg();
    r.reconcile([B, "00:00"]);
    let ids: Vec<_> = r.list(t0).into_iter().map(|s| s.id).collect();
    assert_eq!(ids, ["00:00", B]);
}

#[test]
fn token_debug_redacted() {
    let tok = Token::from_bytes([0xab; 16]);
    let shown = format!("{tok:?} {:?}", LeaseError::NotHeld);
    assert!(!shown.contains("ab") && !shown.contains("171"));
}

#[test]
fn running_operation_keeps_the_lease() {
    let (mut r, t0) = reg();
    let t = claim(&mut r, "one", ReadPolicy::Private, 1, t0);
    let after = t0 + MAX_TTL + secs(1);
    assert!(!r.running(B));
    r.begin(B, &t, t0).unwrap();
    assert!(r.running(B));
    assert_eq!(r.release(B, &t, t0), Err(LeaseError::Running));
    // Its time is up, but the operation still runs.
    assert_eq!(r.check(B, Some(&t), after), Ok(Duration::ZERO));
    assert_eq!(r.release(B, &t, after), Err(LeaseError::Running));
    assert!(r.can_read(B, None, after).is_err());
    let two = r.claim(
        B,
        "two".into(),
        "p".into(),
        ReadPolicy::Public,
        TTL,
        [2; 16],
        after,
    );
    assert_eq!(busy_holder(two.unwrap_err()), "one");
    r.end(B, &t);
    assert!(!r.running(B));
    assert_eq!(r.release(B, &t, after), Err(LeaseError::NotHeld));
    claim(&mut r, "two", ReadPolicy::Public, 2, after);
}
