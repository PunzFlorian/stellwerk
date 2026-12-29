//! Shared state, the discovery thread and the per-board threads.
//!
//! Discovery owns the set of connected devices and decides what to attach. Each attached
//! board gets one std thread that owns its hardware handle, runs commands one at a time
//! and reads serial output in between. The registry, the board list and the serial rings
//! sit behind one std Mutex; `Instant::now()` is read only while holding it.

use std::any::Any;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stellwerk_core::{LeaseError, ReadPolicy, Registry, Token};
use stellwerk_proto::BoardState;
use tokio::sync::{oneshot, watch};

use crate::error::ApiError;
use crate::hw::{AttachError, Board, Error, Flashed, Hw, IdfImage, with_causes};
use crate::port::Port;
use crate::ring::Ring;

/// A flash needs at least this much lease left when it starts.
pub const FLASH_MIN_LEASE: Duration = Duration::from_secs(60);

/// Longest a guard lasts. It cannot be extended.
pub const GUARD_LIMIT: Duration = Duration::from_secs(600);

pub type Reply = oneshot::Sender<Result<(), ApiError>>;

pub struct Shared {
    pub state: Mutex<State>,
    pub events: mpsc::Sender<Event>,
    /// Becomes true on the first SIGTERM/SIGINT.
    pub shutdown: watch::Sender<bool>,
    /// The directory with the links to the virtual ports.
    pub ports: PathBuf,
}

impl Shared {
    pub fn new(events: mpsc::Sender<Event>, ports: PathBuf) -> Self {
        Self {
            state: Mutex::default(),
            events,
            shutdown: watch::Sender::new(false),
            ports,
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Default)]
pub struct State {
    pub reg: Registry,
    /// Connected boards, as discovery last published them.
    pub boards: BTreeMap<String, Entry>,
    /// Serial output per board id. Kept across re-attach so offsets stay monotonic.
    pub rings: HashMap<String, Ring>,
    /// Clients waiting for a board, next one first, by board id. Each is named by the
    /// token its lease will have.
    pub lines: HashMap<String, VecDeque<Token>>,
    /// Board id and token of each client that had to wait and is still connected, by the
    /// id that others may look it up with.
    pub waits: HashMap<String, (String, Token)>,
    /// Leases granted to a waiting client that has not renewed yet, by board id.
    pub unconfirmed: HashMap<String, Token>,
    /// By board id. Read it with [`State::guard`]: one whose time is up can still be here.
    pub guards: HashMap<String, Guard>,
}

/// While it lasts, nobody can flash or reset the board, and nobody new gets it: a program on
/// the virtual port runs an operation that must not be interrupted.
pub struct Guard {
    /// Tells it from a later guard on the same board.
    pub token: Token,
    pub name: String,
    pub purpose: String,
    pub ends_at: Instant,
}

impl Guard {
    pub fn describe(&self, now: Instant) -> String {
        let left = self.ends_at.saturating_duration_since(now);
        let secs = left.as_millis().div_ceil(1000);
        format!("{} ({}), for at most {secs} s", self.name, self.purpose)
    }
}

pub struct Entry {
    pub chip: Option<String>,
    pub state: BoardState,
    /// The board thread's inbox, while attached.
    pub cmd: Option<mpsc::Sender<Msg>>,
    /// The daemon tries to attach it: a detached board with `want` is being re-attached.
    pub want: bool,
}

impl State {
    pub fn guard(&self, id: &str, now: Instant) -> Option<&Guard> {
        self.guards.get(id).filter(|g| now < g.ends_at)
    }

    /// The ring of board `id`, cleared if a private lease started or ended since it was
    /// last touched. Clearing here catches a private lease's passive expiry.
    pub fn ring(&mut self, id: &str, now: Instant) -> &mut Ring {
        let private = self.private(id, now);
        let ring = self.rings.entry(id.to_owned()).or_default();
        if ring.private != private {
            ring.clear();
            ring.private = private;
        }
        ring
    }

    /// Call after a claim or release: clears the ring when a private lease starts or
    /// ends, also when one private lease directly follows another.
    pub fn lease_changed(&mut self, id: &str, now: Instant) {
        let private = self.private(id, now);
        let ring = self.rings.entry(id.to_owned()).or_default();
        if private || ring.private {
            ring.clear();
        }
        ring.private = private;
    }

    fn private(&self, id: &str, now: Instant) -> bool {
        self.reg
            .status(id, now)
            .and_then(|s| s.lease)
            .is_some_and(|l| l.read == ReadPolicy::Private)
    }
}

pub enum Event {
    /// The USB bus changed, or might have.
    Rescan,
    Attach(String, Reply),
    Detach(String, Reply),
    /// A board thread ended on a hardware error or a panic. Carries the attach generation.
    Died(String, u64),
    Shutdown,
}

pub enum Msg {
    Cmd(Cmd),
    Quit,
}

pub struct Cmd {
    pub op: Op,
    pub token: Token,
    /// Ok: a note for the caller, if there is one.
    pub reply: oneshot::Sender<Result<Option<String>, ApiError>>,
}

pub enum Op {
    Flash(IdfImage),
    Reset,
    Write(Vec<u8>),
}

#[derive(Clone, Copy)]
pub struct Timing {
    /// Rescan this often even without hotplug events.
    pub backstop: Duration,
    /// Retry a board another process holds this often.
    pub held_retry: Duration,
    /// Failed attaches back off from `backoff_min`, doubling up to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            backstop: Duration::from_secs(2),
            held_retry: Duration::from_secs(5),
            backoff_min: Duration::from_millis(100),
            backoff_max: Duration::from_secs(5),
        }
    }
}

struct Dev<K> {
    key: K,
    chip: Option<String>,
    /// Attach this board when possible: auto mode, or an attach request. A detach
    /// clears it until the device is replugged.
    want: bool,
    kind: Kind,
}

enum Kind {
    Attached {
        cmd: mpsc::Sender<Msg>,
        thread: JoinHandle<()>,
        generation: u64,
    },
    /// Not attached; if wanted, the next attempt is due at `next`.
    Waiting {
        next: Instant,
        backoff: Duration,
        held: bool,
    },
    Unsupported,
}

struct Discovery<H: Hw> {
    hw: H,
    shared: Arc<Shared>,
    timing: Timing,
    auto: bool,
    devs: HashMap<String, Dev<H::Key>>,
    generation: u64,
}

pub fn spawn_discovery<H: Hw>(
    hw: H,
    shared: Arc<Shared>,
    events: mpsc::Receiver<Event>,
    timing: Timing,
    auto: bool,
) -> JoinHandle<()> {
    let mut d = Discovery {
        hw,
        shared,
        timing,
        auto,
        devs: HashMap::new(),
        generation: 0,
    };
    std::thread::spawn(move || d.run(events))
}

impl<H: Hw> Discovery<H> {
    fn run(&mut self, events: mpsc::Receiver<Event>) {
        let mut next_scan = Instant::now();
        loop {
            let now = Instant::now();
            let due = self.next_retry().map_or(next_scan, |r| r.min(next_scan));
            match events.recv_timeout(due.saturating_duration_since(now)) {
                Ok(Event::Rescan) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Event::Attach(id, reply)) => {
                    let _ = reply.send(self.attach_request(&id));
                }
                Ok(Event::Detach(id, reply)) => {
                    let _ = reply.send(self.detach_request(&id));
                }
                Ok(Event::Died(id, generation)) => self.died(&id, generation),
                Ok(Event::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                    let threads: Vec<_> = self
                        .devs
                        .drain()
                        .filter_map(|(_, d)| quit(d.kind))
                        .collect();
                    self.publish();
                    for t in threads {
                        let _ = t.join();
                    }
                    return;
                }
            }
            self.rescan();
            self.retry_due();
            self.publish();
            next_scan = Instant::now() + self.timing.backstop;
        }
    }

    fn rescan(&mut self) {
        let found = match self.hw.scan() {
            Ok(f) => f,
            Err(e) => return eprintln!("usb scan failed: {e}"),
        };
        // A device with a new key is a replug: drop the old entry, start fresh.
        let gone: Vec<String> = self
            .devs
            .iter()
            .filter(|(id, d)| !found.iter().any(|(f, k)| f == *id && *k == d.key))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            quit(self.devs.remove(&id).expect("listed").kind);
        }
        for (id, key) in found {
            self.devs.entry(id).or_insert(Dev {
                key,
                chip: None,
                want: self.auto,
                kind: Kind::Waiting {
                    next: Instant::now(),
                    backoff: Duration::ZERO,
                    held: false,
                },
            });
        }
    }

    fn next_retry(&self) -> Option<Instant> {
        self.devs
            .values()
            .filter(|d| d.want)
            .filter_map(|d| match d.kind {
                Kind::Waiting { next, .. } => Some(next),
                _ => None,
            })
            .min()
    }

    fn retry_due(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .devs
            .iter()
            .filter(|(_, d)| d.want && matches!(d.kind, Kind::Waiting { next, .. } if next <= now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            let was_held = matches!(self.devs[&id].kind, Kind::Waiting { held: true, .. });
            if let Err(e) = self.try_attach(&id) {
                // Log "held by another process" once, not on every retry.
                if !(was_held && e.code == "held_elsewhere") {
                    eprintln!("attach {id}: {}", e.message);
                }
            }
        }
    }

    fn try_attach(&mut self, id: &str) -> Result<(), ApiError> {
        let timing = self.timing;
        let dev = self.devs.get_mut(id).ok_or_else(|| ApiError::absent(id))?;
        let backoff = match dev.kind {
            Kind::Attached { .. } => return Ok(()),
            Kind::Unsupported => return Err(unsupported(dev.chip.as_deref())),
            Kind::Waiting { backoff, .. } => backoff,
        };
        let now = Instant::now();
        // Before the attach: a private lease that starts or ends from here on changes it.
        let epoch = self.shared.lock().ring(id, Instant::now()).epoch;
        // A panic here would end discovery for every board.
        let attached = catch_unwind(AssertUnwindSafe(|| self.hw.attach(dev.key)))
            .unwrap_or_else(|p| Err(panicked(&*p).into()));
        match attached {
            Ok(board) => {
                self.generation += 1;
                // Before an attach request is answered: its client may open the port next.
                let port = Port::new(&self.shared.ports, id)
                    .inspect_err(|e| eprintln!("board {id}: no virtual port: {e}"))
                    .ok();
                let (tx, rx) = mpsc::channel();
                let (shared, owned_id, generation) =
                    (self.shared.clone(), id.to_owned(), self.generation);
                let thread = std::thread::spawn(move || {
                    board_thread(&owned_id, board, port, &rx, &shared, generation, epoch)
                });
                dev.chip = Some("esp32s3".into());
                dev.kind = Kind::Attached {
                    cmd: tx,
                    thread,
                    generation,
                };
                Ok(())
            }
            Err(AttachError::HeldElsewhere) => {
                dev.kind = Kind::Waiting {
                    next: now + timing.held_retry,
                    backoff: Duration::ZERO,
                    held: true,
                };
                Err(ApiError::new(
                    axum::http::StatusCode::CONFLICT,
                    "held_elsewhere",
                    "board is held by another process",
                ))
            }
            Err(AttachError::Unsupported(chip)) => {
                dev.chip = Some(chip);
                dev.kind = Kind::Unsupported;
                Err(unsupported(dev.chip.as_deref()))
            }
            Err(AttachError::Failed(e)) => {
                let backoff = (backoff * 2).clamp(timing.backoff_min, timing.backoff_max);
                dev.kind = Kind::Waiting {
                    next: now + backoff,
                    backoff,
                    held: false,
                };
                Err(ApiError::hardware(format!("attach failed: {e}")))
            }
        }
    }

    fn attach_request(&mut self, id: &str) -> Result<(), ApiError> {
        self.rescan();
        self.devs
            .get_mut(id)
            .ok_or_else(|| ApiError::absent(id))?
            .want = true;
        let r = self.try_attach(id);
        self.publish();
        r
    }

    fn detach_request(&mut self, id: &str) -> Result<(), ApiError> {
        let dev = self.devs.get_mut(id).ok_or_else(|| ApiError::absent(id))?;
        let old = {
            let mut st = self.shared.lock();
            let now = Instant::now();
            let lease = st.reg.status(id, now).and_then(|s| s.lease);
            if let Some(guard) = st.guard(id, now) {
                return Err(ApiError::busy_guarded(guard, lease.as_ref(), now));
            }
            if let Some(lease) = lease {
                return Err(LeaseError::Busy(lease).into());
            }
            // Free only until the next in line looks again.
            if matches!(dev.kind, Kind::Attached { .. })
                && st.lines.get(id).is_some_and(|l| !l.is_empty())
            {
                return Err(ApiError::line());
            }
            dev.want = false;
            let old = std::mem::replace(
                &mut dev.kind,
                Kind::Waiting {
                    next: Instant::now(),
                    backoff: Duration::ZERO,
                    held: false,
                },
            );
            // Unpublish under the same lock as the lease check, so no claim slips in.
            publish_locked(&mut st, &self.devs);
            old
        };
        // Answer only once the board thread has let go of the hardware.
        if let Some(thread) = quit(old) {
            let _ = thread.join();
        }
        Ok(())
    }

    fn died(&mut self, id: &str, generation: u64) {
        let Some(dev) = self.devs.get_mut(id) else {
            return;
        };
        if matches!(dev.kind, Kind::Attached { generation: g, .. } if g == generation) {
            // The thread is exiting; dropping its handle detaches it.
            dev.kind = Kind::Waiting {
                next: Instant::now() + self.timing.backoff_min,
                backoff: self.timing.backoff_min,
                held: false,
            };
        }
    }

    fn publish(&self) {
        publish_locked(&mut self.shared.lock(), &self.devs);
    }
}

/// Tell a board thread to stop. Returns its handle, to join on shutdown.
fn quit(kind: Kind) -> Option<JoinHandle<()>> {
    match kind {
        Kind::Attached { cmd, thread, .. } => {
            let _ = cmd.send(Msg::Quit);
            Some(thread)
        }
        _ => None,
    }
}

fn unsupported(chip: Option<&str>) -> ApiError {
    ApiError::new(
        axum::http::StatusCode::CONFLICT,
        "unsupported",
        format!("unsupported chip: {}", chip.unwrap_or("unknown")),
    )
}

fn publish_locked<K>(st: &mut State, devs: &HashMap<String, Dev<K>>) {
    st.boards = devs
        .iter()
        .map(|(id, d)| {
            let (state, cmd) = match &d.kind {
                Kind::Attached { cmd, .. } => (BoardState::Attached, Some(cmd.clone())),
                Kind::Unsupported => (BoardState::Unsupported, None),
                Kind::Waiting { held: true, .. } => (BoardState::HeldElsewhere, None),
                Kind::Waiting { .. } => (BoardState::Detached, None),
            };
            let chip = d.chip.clone();
            let want = d.want;
            (
                id.clone(),
                Entry {
                    chip,
                    state,
                    cmd,
                    want,
                },
            )
        })
        .collect();
    let held: Vec<&str> = st
        .boards
        .iter()
        .filter(|(_, e)| e.state == BoardState::Attached)
        .map(|(id, _)| id.as_str())
        .collect();
    st.reg.reconcile(held);
    // Serial reads waiting on a board that left re-check it now, not at their deadline.
    for (id, ring) in &st.rings {
        if st
            .boards
            .get(id)
            .is_none_or(|e| e.state != BoardState::Attached)
        {
            ring.end_tx.send_modify(|_| {});
        }
    }
}

fn board_thread(
    id: &str,
    mut board: Box<dyn Board>,
    mut port: Option<Port>,
    inbox: &mpsc::Receiver<Msg>,
    shared: &Shared,
    generation: u64,
    epoch: u64,
) {
    // Every end but a requested one must report `Died`, a panic included: otherwise the
    // board stays listed as attached with nobody serving it.
    if let Err(error) = caught(|| serve_board(id, &mut *board, port.as_mut(), inbox, shared, epoch))
    {
        eprintln!("board {id}: {error}; re-attaching");
        drop(port);
        drop(board);
        let _ = shared.events.send(Event::Died(id.to_owned(), generation));
    }
}

/// Run `f`, turning a panic into an error.
fn caught<T, E: Into<Error>>(f: impl FnOnce() -> Result<T, E>) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r.map_err(|e| with_causes(&*e.into())),
        Err(p) => Err(panicked(&*p)),
    }
}

fn panicked(payload: &(dyn Any + Send)) -> String {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    format!("panicked: {}", message.unwrap_or("no message"))
}

/// Serve one board until it is told to quit. An `Err` is a hardware error. `last_epoch` is
/// the ring's epoch from before the attach.
pub(crate) fn serve_board(
    id: &str,
    board: &mut dyn Board,
    mut port: Option<&mut Port>,
    inbox: &mpsc::Receiver<Msg>,
    shared: &Shared,
    mut last_epoch: u64,
) -> Result<(), String> {
    let mut buf = vec![0u8; 4096];
    loop {
        let cmd = match inbox.try_recv() {
            Ok(Msg::Cmd(cmd)) => Some(cmd),
            Ok(Msg::Quit) | Err(TryRecvError::Disconnected) => return Ok(()),
            Err(TryRecvError::Empty) => None,
        };
        let epoch = {
            let mut st = shared.lock();
            let now = Instant::now();
            st.ring(id, now).epoch
        };
        // The ring was cleared (a private lease started or ended): bytes still in the
        // tty buffer belong to the old lease, so drop them too. The same goes for what the
        // program wrote.
        if last_epoch != epoch {
            if let Some(p) = &mut port {
                p.clear();
                p.drop_input();
            }
            board
                .discard_sent()
                .and_then(|()| board.clear_input())
                .map_err(|e| format!("serial clear: {e}"))?;
        }
        last_epoch = epoch;
        // After the clear, which would also drop what the board prints in response.
        if let Some(cmd) = cmd {
            run(id, board, port.as_deref_mut(), cmd, shared)?;
            continue;
        }
        if let Some(p) = &mut port {
            let output = p.turn(board.fd());
            if !p.input.is_empty() {
                // Check and send under one lock, so nothing is sent after a private claim.
                let mut st = shared.lock();
                let ring = st.ring(id, Instant::now());
                if ring.private {
                    p.input.clear();
                } else if ring.epoch == epoch {
                    let n = board
                        .try_write(&p.input)
                        .map_err(|e| format!("serial write failed: {e}"))?;
                    p.input.drain(..n);
                }
            }
            if !output {
                continue;
            }
        }
        match board.read(&mut buf) {
            Ok(0) => return Err("serial port closed".into()),
            Ok(n) => {
                let mut st = shared.lock();
                let now = Instant::now();
                let ring = st.ring(id, now);
                // A private lease started or ended during the read: these bytes may
                // belong to the previous lease, so nobody gets them.
                if ring.epoch != epoch {
                    continue;
                }
                ring.push(&buf[..n]);
                let private = ring.private;
                drop(st);
                if let Some(p) = &mut port
                    && !private
                {
                    p.push(&buf[..n]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(format!("serial read: {e}")),
        }
    }
}

/// Outer error: the hardware failed. Inner: refused, the board is fine.
type OpResult = Result<Result<Option<String>, ApiError>, String>;

/// Run one command. An `Err` is a hardware error: the caller drops the board.
fn run(
    id: &str,
    board: &mut dyn Board,
    mut port: Option<&mut Port>,
    cmd: Cmd,
    shared: &Shared,
) -> Result<(), String> {
    // The client disconnected while the command was queued.
    if cmd.reply.is_closed() {
        return Ok(());
    }
    let check = |st: &State, now| match (&cmd.op, st.reg.check(id, Some(&cmd.token), now)) {
        _ if *shared.shutdown.borrow() => Err(ApiError::shutting_down()),
        (_, Err(LeaseError::Absent)) => Err(ApiError::absent(id)),
        (_, Err(e)) => Err(e.into()),
        (Op::Flash(_) | Op::Reset, Ok(_)) if let Some(guard) = st.guard(id, now) => {
            Err(ApiError::guarded(guard, now))
        }
        (Op::Flash(_), Ok(left)) if left < FLASH_MIN_LEASE => Err(ApiError::lease_expiring(left)),
        // Two writers would mix their input.
        (Op::Write(_), Ok(_))
            if !st.private(id, now) && port.as_ref().is_some_and(|p| !p.hung_up()) =>
        {
            Err(ApiError::port_in_use())
        }
        (_, Ok(left)) => Ok(left),
    };
    let start = || {
        // Before the mark: opening a file can block for good (a FIFO, a stalled network
        // mount), and that must not keep the lease live.
        if let Op::Flash(image) = &cmd.op {
            check(&shared.lock(), Instant::now())?;
            caught(|| board.check_image(image))
                .map_err(|e| ApiError::bad_request(format!("bad image: {e}")))?;
        }
        // Check and mark under one lock, so no release or claim slips in between.
        let mut st = shared.lock();
        let now = Instant::now();
        let left = check(&st, now)?;
        st.reg.begin(id, &cmd.token, now)?;
        Ok::<_, ApiError>(now + left)
    };
    let expires_at = match start() {
        Ok(t) => t,
        Err(e) => {
            let _ = cmd.reply.send(Err(e));
            return Ok(());
        }
    };
    // Only a serial write can stop halfway. Without this, firmware that reads slowly
    // could hold the board past the lease for as long as it likes.
    let stop = || cmd.reply.is_closed() || Instant::now() >= expires_at;
    let result: OpResult = match &cmd.op {
        Op::Flash(image) => without_input(port, || {
            caught(|| {
                board.flash(image).map(|f| match f {
                    Flashed::Done(note) => Ok(note),
                    Flashed::Refused(why) => Err(ApiError::would_not_start(&why)),
                    Flashed::Failed(why) => Err(ApiError::hardware(format!(
                        "nothing written, board restarted: {why}"
                    ))),
                })
            })
        })
        .map_err(|e| format!("flash state unknown: {e}")),
        Op::Reset => without_input(port, || caught(|| board.reset().map(|()| Ok(None))))
            .map_err(|e| format!("reset failed: {e}")),
        Op::Write(data) => {
            // First what a program wrote before it left.
            let mut all = Vec::new();
            if let Some(p) = &mut port
                && !shared.lock().private(id, Instant::now())
            {
                p.read_rest();
                all.append(&mut p.input);
            }
            caught(|| {
                if !all.is_empty() {
                    // Not with `write`: `discard_sent` covers only what `try_write` sent.
                    let sent = board.try_write(&all)?;
                    all.drain(..sent);
                }
                all.extend(data);
                match board.write(&all, &stop) {
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                        Ok(Err(ApiError::write_timeout()))
                    }
                    r => r.map(|()| Ok(None)),
                }
            })
            .map_err(|e| format!("serial write failed: {e}"))
        }
    };
    // Before the reply, so a client that releases right after it is not refused.
    shared.lock().reg.end(id, &cmd.token);
    let (reply, end) = match result {
        Ok(reply) => (reply, Ok(())),
        Err(e) => (Err(ApiError::hardware(e.clone())), Err(e)),
    };
    let _ = cmd.reply.send(reply);
    end
}

/// Run `op`, and throw away what the program on `port` writes meanwhile. Not only at the end:
/// the program would wait halfway through a message, and send the rest of it to the firmware
/// that runs then.
fn without_input(port: Option<&mut Port>, op: impl FnOnce() -> OpResult) -> OpResult {
    let Some(port) = port else { return op() };
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        // `s.spawn` would panic instead, and the lease would never end.
        let dropping = thread::Builder::new().spawn_scoped(s, || {
            while !done.load(Ordering::Acquire) {
                port.drop_input();
                thread::park_timeout(Duration::from_millis(10));
            }
            port.drop_input();
        });
        let dropping = match dropping {
            Ok(t) => t,
            Err(e) => {
                let why = format!("nothing done, cannot start a thread: {e}");
                return Ok(Err(ApiError::hardware(why)));
            }
        };
        let result = op();
        done.store(true, Ordering::Release);
        dropping.thread().unpark();
        result
    })
}
