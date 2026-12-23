//! Property tests: random operations and time steps on a `Registry` over three boards,
//! checked against a small reference model and lease invariants after every step.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use stellwerk_core::{LeaseError, MAX_TTL, ReadPolicy, Registry, Token};

const BOARDS: [&str; 3] = ["A", "B", "C"];
const MAX_TTL_MS: u64 = MAX_TTL.as_millis() as u64;

#[derive(Clone, Debug)]
enum Op {
    /// Let time pass.
    Wait(u64),
    /// Jump to the moment a board's lease ends, where `<` and `<=` differ.
    ToExpiry(usize),
    /// Set which boards are present; a board left out is unplugged.
    Reconcile([bool; 3]),
    Claim {
        board: usize,
        ttl: u64,
        private: bool,
    },
    Renew {
        board: usize,
        token: Pick,
        ttl: u64,
    },
    Release {
        board: usize,
        token: Pick,
    },
    Begin {
        board: usize,
        token: Pick,
    },
    End {
        board: usize,
        token: Pick,
    },
    Check {
        board: usize,
        token: Option<Pick>,
    },
    CanRead {
        board: usize,
        token: Option<Pick>,
    },
}

/// A token handed out earlier (by index, wrapping), or one never handed out.
#[derive(Clone, Copy, Debug)]
enum Pick {
    Issued(usize),
    Forged,
}

fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![4 => any::<usize>().prop_map(Pick::Issued), 1 => Just(Pick::Forged)]
}

/// TTLs in ms: mostly valid, sometimes zero or over MAX_TTL.
fn ttl() -> impl Strategy<Value = u64> {
    prop_oneof![
        6 => 1..=MAX_TTL_MS,
        1 => Just(0u64),
        1 => MAX_TTL_MS + 1..=MAX_TTL_MS + 10_000,
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let board = 0..BOARDS.len();
    prop_oneof![
        1 => board.clone().prop_map(Op::ToExpiry),
        3 => prop_oneof![0..2_000u64, 0..=MAX_TTL_MS + 1_000].prop_map(Op::Wait),
        1 => any::<[bool; 3]>().prop_map(Op::Reconcile),
        3 => (board.clone(), ttl(), any::<bool>())
            .prop_map(|(board, ttl, private)| Op::Claim { board, ttl, private }),
        2 => (board.clone(), pick(), ttl())
            .prop_map(|(board, token, ttl)| Op::Renew { board, token, ttl }),
        2 => (board.clone(), pick()).prop_map(|(board, token)| Op::Release { board, token }),
        2 => (board.clone(), pick()).prop_map(|(board, token)| Op::Begin { board, token }),
        2 => (board.clone(), pick()).prop_map(|(board, token)| Op::End { board, token }),
        2 => (board.clone(), proptest::option::of(pick()))
            .prop_map(|(board, token)| Op::Check { board, token }),
        2 => (board, proptest::option::of(pick()))
            .prop_map(|(board, token)| Op::CanRead { board, token }),
    ]
}

/// The model's lease: which issued token holds it, and when it ends (ms since start).
#[derive(Clone, Copy)]
struct Lease {
    token: usize,
    private: bool,
    expires_at: u64,
    running: u32,
}

impl Lease {
    fn live(&self, now: u64) -> bool {
        self.running > 0 || now < self.expires_at
    }
}

/// Reference model of one board. `known` is false until the board was first present.
#[derive(Clone, Copy, Default)]
struct Slot {
    known: bool,
    present: bool,
    lease: Option<Lease>,
}

impl Slot {
    fn live(&self, now: u64) -> Option<Lease> {
        self.lease.filter(|l| l.live(now))
    }
}

/// The outcome of a call, as the model predicts it.
#[derive(Debug, PartialEq)]
enum Out {
    Ok,
    /// Busy, held by this issued token, for this long.
    Busy(usize, Duration),
    NotHeld,
    Absent,
    InvalidTtl,
    Running,
}

fn out<T>(r: Result<T, LeaseError>) -> Out {
    match r {
        Ok(_) => Out::Ok,
        Err(LeaseError::Busy(l)) => {
            let token = l.holder.strip_prefix('h').unwrap().parse().unwrap();
            Out::Busy(token, l.expires_in)
        }
        Err(LeaseError::NotHeld) => Out::NotHeld,
        Err(LeaseError::Absent) => Out::Absent,
        Err(LeaseError::InvalidTtl) => Out::InvalidTtl,
        Err(LeaseError::Running) => Out::Running,
        Err(e) => panic!("unexpected error {e:?}"),
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

struct World {
    reg: Registry,
    t0: Instant,
    now: u64,
    model: [Slot; 3],
    /// Every token handed out, with the board it was for.
    issued: Vec<(usize, Token)>,
    /// Tokens whose lease was released or ran out: they never work again.
    dead: HashSet<usize>,
}

impl World {
    fn new() -> Self {
        Self {
            reg: Registry::new(),
            t0: Instant::now(),
            now: 0,
            model: [Slot::default(); 3],
            issued: Vec::new(),
            dead: HashSet::new(),
        }
    }

    fn at(&self) -> Instant {
        self.t0 + ms(self.now)
    }

    /// The token picked, as its index (None if forged) and value.
    fn token(&self, p: Pick) -> (Option<usize>, Token) {
        match p {
            Pick::Issued(i) if !self.issued.is_empty() => {
                let i = i % self.issued.len();
                (Some(i), self.issued[i].1.clone())
            }
            _ => (None, Token::from_bytes([0xff; 16])),
        }
    }

    fn busy(&self, l: Lease) -> Out {
        Out::Busy(l.token, ms(l.expires_at.saturating_sub(self.now)))
    }

    /// Error order of claim, check and can_read: unknown or absent board first.
    fn absent(&self, b: usize) -> bool {
        !self.model[b].known || !self.model[b].present
    }

    fn step(&mut self, op: &Op) {
        match *op {
            Op::Wait(n) => self.now += n,
            Op::ToExpiry(b) => {
                if let Some(l) = self.model[b].lease {
                    self.now = self.now.max(l.expires_at);
                }
            }
            Op::Reconcile(present) => {
                let held = (0..3).filter(|&b| present[b]).map(|b| BOARDS[b]);
                self.reg.reconcile(held);
                for (slot, p) in self.model.iter_mut().zip(present) {
                    slot.present = p;
                    slot.known |= p;
                }
            }
            Op::Claim {
                board,
                ttl,
                private,
            } => {
                let id = self.issued.len();
                let read = if private {
                    ReadPolicy::Private
                } else {
                    ReadPolicy::Public
                };
                // Unique secrets, as the daemon's random ones are.
                let mut secret = [0u8; 16];
                secret[..8].copy_from_slice(&(id as u64).to_le_bytes());
                let r = self.reg.claim(
                    BOARDS[board],
                    format!("h{id}"),
                    "p".into(),
                    read,
                    ms(ttl),
                    secret,
                    self.at(),
                );
                let want = if self.absent(board) {
                    Out::Absent
                } else if let Some(l) = self.model[board].live(self.now) {
                    self.busy(l)
                } else if ttl == 0 || ttl > MAX_TTL_MS {
                    Out::InvalidTtl
                } else {
                    Out::Ok
                };
                if let Ok(t) = &r {
                    // The previous lease, if any, ran out: its token is dead for good.
                    if let Some(old) = self.model[board].lease {
                        self.dead.insert(old.token);
                    }
                    self.issued.push((board, t.clone()));
                    self.model[board].lease = Some(Lease {
                        token: id,
                        private,
                        expires_at: self.now + ttl,
                        running: 0,
                    });
                }
                assert_eq!(out(r), want, "claim");
            }
            Op::Renew { board, token, ttl } => {
                let (i, t) = self.token(token);
                let before = self.reg_left(board);
                let r = self.reg.renew(BOARDS[board], &t, ms(ttl), self.at());
                let mine = self.mine(board, i);
                let want = if ttl == 0 || ttl > MAX_TTL_MS {
                    Out::InvalidTtl
                } else if mine.is_some() {
                    Out::Ok
                } else {
                    Out::NotHeld
                };
                assert_eq!(out(r), want, "renew");
                if let (Some(l), Out::Ok) = (mine, want) {
                    let expires_at = l.expires_at.max(self.now + ttl);
                    self.model[board].lease = Some(Lease { expires_at, ..l });
                    let after = self.reg_left(board);
                    assert!(after >= before, "renew shortened {before:?} to {after:?}");
                }
            }
            Op::Release { board, token } => {
                let (i, t) = self.token(token);
                let r = self.reg.release(BOARDS[board], &t, self.at());
                let want = match self.mine(board, i) {
                    Some(l) if l.running > 0 => Out::Running,
                    Some(l) => {
                        self.model[board].lease = None;
                        self.dead.insert(l.token);
                        Out::Ok
                    }
                    None => Out::NotHeld,
                };
                assert_eq!(out(r), want, "release");
            }
            Op::Begin { board, token } => {
                let (i, t) = self.token(token);
                let r = self.reg.begin(BOARDS[board], &t, self.at());
                let want = match self.mine(board, i) {
                    Some(l) => {
                        let running = l.running + 1;
                        self.model[board].lease = Some(Lease { running, ..l });
                        Out::Ok
                    }
                    None => Out::NotHeld,
                };
                assert_eq!(out(r), want, "begin");
            }
            Op::End { board, token } => {
                let (i, t) = self.token(token);
                self.reg.end(BOARDS[board], &t);
                if let Some(l) = self.mine(board, i) {
                    let running = l.running.saturating_sub(1);
                    self.model[board].lease = Some(Lease { running, ..l });
                }
            }
            Op::Check { board, token } => {
                let (i, t) = token.map(|p| self.token(p)).unzip();
                let r = self.reg.check(BOARDS[board], t.as_ref(), self.at());
                let left = r.as_ref().ok().copied();
                let want = if self.absent(board) {
                    Out::Absent
                } else {
                    match self.model[board].live(self.now) {
                        Some(l) if i.flatten() == Some(l.token) => Out::Ok,
                        Some(l) if token.is_none() => self.busy(l),
                        _ => Out::NotHeld,
                    }
                };
                assert_eq!(out(r), want, "check");
                if let Some(left) = left {
                    assert_eq!(left, self.lease_left(board), "check: time left");
                }
            }
            Op::CanRead { board, token } => {
                let (i, t) = token.map(|p| self.token(p)).unzip();
                let r = self.reg.can_read(BOARDS[board], t.as_ref(), self.at());
                let want = if self.absent(board) {
                    Out::Absent
                } else {
                    match self.model[board].live(self.now) {
                        Some(l) if l.private && token.is_none() => self.busy(l),
                        Some(l) if l.private && i.flatten() != Some(l.token) => Out::NotHeld,
                        _ => Out::Ok,
                    }
                };
                assert_eq!(out(r), want, "can_read");
            }
        }
        self.invariants();
    }

    /// The live model lease on `board` if issued token `i` holds it.
    fn mine(&self, board: usize, i: Option<usize>) -> Option<Lease> {
        self.model[board]
            .live(self.now)
            .filter(|l| Some(l.token) == i)
    }

    /// Time left on `board`'s live lease, as the registry reports it.
    fn reg_left(&self, board: usize) -> Duration {
        let status = self.reg.status(BOARDS[board], self.at());
        status
            .and_then(|s| s.lease)
            .map_or(Duration::ZERO, |l| l.expires_in)
    }

    fn lease_left(&self, board: usize) -> Duration {
        self.model[board]
            .live(self.now)
            .map_or(Duration::ZERO, |l| {
                ms(l.expires_at.saturating_sub(self.now))
            })
    }

    fn invariants(&mut self) {
        let now = self.at();
        for (b, id) in BOARDS.iter().enumerate() {
            let slot = self.model[b];
            // Leases that ran out are dead, whether or not anyone noticed.
            if let Some(l) = slot.lease.filter(|l| !l.live(self.now)) {
                self.dead.insert(l.token);
            }
            let status = self.reg.status(id, now);
            let lease = status.as_ref().and_then(|s| s.lease.clone());
            // At most one live lease per board, and it is the model's.
            match (slot.live(self.now), &lease) {
                (Some(l), Some(info)) => {
                    assert_eq!(info.holder, format!("h{}", l.token));
                    assert_eq!(info.expires_in, ms(l.expires_at.saturating_sub(self.now)));
                    assert!(
                        info.expires_in <= MAX_TTL,
                        "{:?} over MAX_TTL",
                        info.expires_in
                    );
                }
                (None, None) => {}
                (m, r) => panic!("board {id}: model lease {}, registry {r:?}", m.is_some()),
            }
            let listed = slot.present || lease.is_some();
            assert_eq!(status.is_some(), listed, "board {id} listed");
        }
        // A dead token never works again, on any board. Renew and release change
        // nothing when they fail, so probing with them is safe.
        for &i in &self.dead {
            let t = &self.issued[i].1;
            for id in BOARDS {
                let one_s = Duration::from_secs(1);
                assert!(
                    self.reg.check(id, Some(t), now).is_err(),
                    "check {i} on {id}"
                );
                assert_eq!(self.reg.renew(id, t, one_s, now), Err(LeaseError::NotHeld));
                assert_eq!(self.reg.release(id, t, now), Err(LeaseError::NotHeld));
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn registry_matches_model(ops in proptest::collection::vec(op(), 1..80)) {
        let mut w = World::new();
        // Start with every board present, so claims have something to work on.
        w.step(&Op::Reconcile([true; 3]));
        for op in &ops {
            w.step(op);
        }
    }
}
