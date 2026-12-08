//! Leases and the board registry. Pure logic: no IO, no tokio, no clock reads.
//!
//! Every call takes `now`, so the caller owns time and tests are deterministic. Expiry is
//! evaluated lazily: a lease is live while `now < expires_at` and is treated as absent
//! everywhere once that no longer holds. No sweeper is needed. Read `now` while holding
//! the lock around the `Registry`, so calls see time in order.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

/// Longest TTL a claim or renew may ask for. Active clients renew well within it; a
/// dead one frees the board within this time at most.
pub const MAX_TTL: Duration = Duration::from_secs(600);

/// A lease's secret. 128 random bits supplied by the caller (the daemon reads them from
/// the OS), fresh per lease, so a token from an earlier lease never matches a later one.
#[derive(Clone, PartialEq, Eq)]
pub struct Token([u8; 16]);

impl Token {
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// Who may read a leased board's serial output besides the holder.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadPolicy {
    /// Everyone may read.
    #[default]
    Public,
    /// Only the holder may read.
    Private,
}

/// A lease as others may see it: no token, no `Instant`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseInfo {
    pub holder: String,
    pub purpose: String,
    pub read: ReadPolicy,
    pub expires_in: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardStatus {
    pub id: String,
    pub present: bool,
    pub lease: Option<LeaseInfo>,
}

#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseError {
    /// Someone else holds a live lease.
    Busy(LeaseInfo),
    /// No live lease matches: expired, released, or never claimed.
    NotHeld,
    /// The board is unknown or unplugged right now.
    Absent,
    /// The TTL is zero or longer than [`MAX_TTL`].
    InvalidTtl,
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LeaseError::Busy(l) => write!(
                f,
                "busy, held by {} ({}, expires in {}s)",
                l.holder,
                l.purpose,
                l.expires_in.as_secs()
            ),
            LeaseError::NotHeld => f.write_str("no live lease for this token"),
            LeaseError::Absent => f.write_str("board not present"),
            LeaseError::InvalidTtl => {
                write!(f, "ttl must be between 1s and {}s", MAX_TTL.as_secs())
            }
        }
    }
}

impl std::error::Error for LeaseError {}

struct Lease {
    token: Token,
    holder: String,
    purpose: String,
    read: ReadPolicy,
    expires_at: Instant,
}

impl Lease {
    fn info(&self, now: Instant) -> LeaseInfo {
        LeaseInfo {
            holder: self.holder.clone(),
            purpose: self.purpose.clone(),
            read: self.read,
            expires_in: self.expires_at.saturating_duration_since(now),
        }
    }
}

#[derive(Default)]
struct Slot {
    present: bool,
    lease: Option<Lease>,
}

impl Slot {
    fn live(&self, now: Instant) -> Option<&Lease> {
        self.lease.as_ref().filter(|l| now < l.expires_at)
    }
}

/// All known boards and their leases, keyed by a stable board id (the USB serial).
#[derive(Default)]
pub struct Registry {
    slots: HashMap<String, Slot>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `present` from `held`, the full set of boards the daemon holds right now.
    /// Every other board is absent; its lease, if any, survives until its TTL runs out.
    /// Taking the whole set makes the result independent of hotplug event order.
    pub fn reconcile<'a>(&mut self, held: impl IntoIterator<Item = &'a str>) {
        for slot in self.slots.values_mut() {
            slot.present = false;
        }
        for id in held {
            self.slots.entry(id.to_owned()).or_default().present = true;
        }
    }

    /// Present boards, plus absent ones that still carry a live lease. Sorted by id.
    pub fn list(&self, now: Instant) -> Vec<BoardStatus> {
        let mut out: Vec<_> = self
            .slots
            .keys()
            .filter_map(|id| self.status(id, now))
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn status(&self, id: &str, now: Instant) -> Option<BoardStatus> {
        let slot = self.slots.get(id)?;
        let lease = slot.live(now).map(|l| l.info(now));
        (slot.present || lease.is_some()).then(|| BoardStatus {
            id: id.to_owned(),
            present: slot.present,
            lease,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn claim(
        &mut self,
        id: &str,
        holder: String,
        purpose: String,
        read: ReadPolicy,
        ttl: Duration,
        secret: [u8; 16],
        now: Instant,
    ) -> Result<Token, LeaseError> {
        let slot = self.slots.get_mut(id).ok_or(LeaseError::Absent)?;
        if !slot.present {
            return Err(LeaseError::Absent);
        }
        if let Some(l) = slot.live(now) {
            return Err(LeaseError::Busy(l.info(now)));
        }
        let expires_at = expiry(ttl, now)?;
        let token = Token(secret);
        slot.lease = Some(Lease {
            token: token.clone(),
            holder,
            purpose,
            read,
            expires_at,
        });
        Ok(token)
    }

    /// Extend the lease to expire no earlier than `now + ttl`; it never shortens it.
    /// Works while the board is absent.
    pub fn renew(
        &mut self,
        id: &str,
        token: &Token,
        ttl: Duration,
        now: Instant,
    ) -> Result<(), LeaseError> {
        let expires_at = expiry(ttl, now)?;
        let lease = self.held_mut(id, token, now)?;
        lease.expires_at = lease.expires_at.max(expires_at);
        Ok(())
    }

    pub fn release(&mut self, id: &str, token: &Token, now: Instant) -> Result<(), LeaseError> {
        self.held_mut(id, token, now)?;
        self.slots.get_mut(id).expect("checked").lease = None;
        Ok(())
    }

    /// Gate for every mutating operation (flash, reset, serial write). Returns the time
    /// left on the caller's lease.
    pub fn check(
        &self,
        id: &str,
        token: Option<&Token>,
        now: Instant,
    ) -> Result<Duration, LeaseError> {
        let slot = self.slots.get(id).ok_or(LeaseError::Absent)?;
        if !slot.present {
            return Err(LeaseError::Absent);
        }
        match slot.live(now) {
            Some(l) if Some(&l.token) == token => Ok(l.expires_at - now),
            Some(l) => Err(LeaseError::Busy(l.info(now))),
            None => Err(LeaseError::NotHeld),
        }
    }

    /// Gate for reading serial output: open unless a live Private lease is held by
    /// someone else.
    pub fn can_read(
        &self,
        id: &str,
        token: Option<&Token>,
        now: Instant,
    ) -> Result<(), LeaseError> {
        let slot = self.slots.get(id).ok_or(LeaseError::Absent)?;
        if !slot.present {
            return Err(LeaseError::Absent);
        }
        match slot.live(now) {
            Some(l) if l.read == ReadPolicy::Private && Some(&l.token) != token => {
                Err(LeaseError::Busy(l.info(now)))
            }
            _ => Ok(()),
        }
    }

    /// The live lease matching `token`, for renew and release. Anything else is
    /// `NotHeld`: the caller's lease is gone, whoever holds the board now.
    fn held_mut(
        &mut self,
        id: &str,
        token: &Token,
        now: Instant,
    ) -> Result<&mut Lease, LeaseError> {
        let slot = self.slots.get_mut(id).ok_or(LeaseError::NotHeld)?;
        match slot.lease.as_mut().filter(|l| now < l.expires_at) {
            Some(l) if &l.token == token => Ok(l),
            _ => Err(LeaseError::NotHeld),
        }
    }
}

fn expiry(ttl: Duration, now: Instant) -> Result<Instant, LeaseError> {
    if ttl.is_zero() || ttl > MAX_TTL {
        return Err(LeaseError::InvalidTtl);
    }
    now.checked_add(ttl).ok_or(LeaseError::InvalidTtl)
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: &str = "80:B5:4E:E9:98:74";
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
        assert_eq!(
            busy_holder(r.check(B, Some(&old), t0 + TTL).map(drop).unwrap_err()),
            "b"
        );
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
    fn read_private_lease_busy_for_others_ok_for_holder() {
        let (mut r, t0) = reg();
        let tok = claim(&mut r, "a", ReadPolicy::Private, 1, t0);
        assert_eq!(r.can_read(B, Some(&tok), t0), Ok(()));
        assert_eq!(busy_holder(r.can_read(B, None, t0).unwrap_err()), "a");
        let other = Token::from_bytes([9; 16]);
        assert_eq!(
            busy_holder(r.can_read(B, Some(&other), t0).unwrap_err()),
            "a"
        );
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
}
