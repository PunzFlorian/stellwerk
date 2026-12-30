//! Leases and the board registry. Pure logic: no IO, no tokio, no clock reads.
//!
//! Every call takes `now`, so the caller owns time and tests are deterministic. Expiry is
//! evaluated lazily: a lease is live while `now < expires_at` or while an operation runs
//! under it, and is treated as absent everywhere once neither holds. No sweeper is needed.
//! Read `now` while holding the lock around the `Registry`, so calls see time in order.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

/// Longest TTL a claim or renew may ask for. Active clients renew well within it; a
/// dead one frees the board within this time at most, or when its last operation ends.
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
    /// An operation is running under the lease, so it cannot be released.
    Running,
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LeaseError::Busy(l) => write!(
                f,
                "busy, held by {} ({}, {}expires in {}s)",
                l.holder,
                l.purpose,
                match l.read {
                    ReadPolicy::Public => "",
                    ReadPolicy::Private => "private read, ",
                },
                l.expires_in.as_secs()
            ),
            LeaseError::NotHeld => f.write_str("no live lease for this token"),
            LeaseError::Absent => f.write_str("board not present"),
            LeaseError::InvalidTtl => {
                write!(f, "ttl must be between 1s and {}s", MAX_TTL.as_secs())
            }
            LeaseError::Running => f.write_str(
                "an operation (flash, reset or serial write) is still running on this board, release it when that ends",
            ),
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
    /// Operations running now. A count: after a replug, the old board thread may still be
    /// ending one while the new thread starts another.
    running: u32,
}

impl Lease {
    fn live(&self, now: Instant) -> bool {
        self.running > 0 || now < self.expires_at
    }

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
        self.lease.as_ref().filter(|l| l.live(now))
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
            running: 0,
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

    /// End the lease. Refused with `Running` while an operation runs under it.
    pub fn release(&mut self, id: &str, token: &Token, now: Instant) -> Result<(), LeaseError> {
        if self.held_mut(id, token, now)?.running > 0 {
            return Err(LeaseError::Running);
        }
        self.slots.get_mut(id).expect("checked").lease = None;
        Ok(())
    }

    /// Mark an operation as running under the lease: it stays live until [`Registry::end`],
    /// even past its expiry time. Every `begin` needs exactly one `end`.
    pub fn begin(&mut self, id: &str, token: &Token, now: Instant) -> Result<(), LeaseError> {
        self.held_mut(id, token, now)?.running += 1;
        Ok(())
    }

    /// The operation ended. If the expiry time has passed, so has the lease.
    pub fn end(&mut self, id: &str, token: &Token) {
        let lease = self.slots.get_mut(id).and_then(|s| s.lease.as_mut());
        if let Some(l) = lease.filter(|l| &l.token == token) {
            l.running = l.running.saturating_sub(1);
        }
    }

    /// Whether an operation runs on the board right now.
    pub fn running(&self, id: &str) -> bool {
        let lease = self.slots.get(id).and_then(|s| s.lease.as_ref());
        lease.is_some_and(|l| l.running > 0)
    }

    /// Gate for every mutating operation (flash, reset, serial write). Returns the time
    /// left on the caller's lease, zero if only a running operation keeps it live. A token that does not match is `NotHeld`, whoever
    /// holds the board now; `Busy` is only for a call without a token.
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
            Some(l) if Some(&l.token) == token => Ok(l.expires_at.saturating_duration_since(now)),
            Some(l) if token.is_none() => Err(LeaseError::Busy(l.info(now))),
            _ => Err(LeaseError::NotHeld),
        }
    }

    /// The live lease matching `token`, also while the board is unplugged.
    pub fn held(&self, id: &str, token: &Token, now: Instant) -> Option<LeaseInfo> {
        let lease = self.slots.get(id)?.live(now)?;
        (&lease.token == token).then(|| lease.info(now))
    }

    /// Gate for reading serial output: open unless a live Private lease is held by
    /// someone else. Then a token that does not match is `NotHeld`, no token is `Busy`.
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
                Err(match token {
                    Some(_) => LeaseError::NotHeld,
                    None => LeaseError::Busy(l.info(now)),
                })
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
        match slot.lease.as_mut().filter(|l| l.live(now)) {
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
mod tests;
