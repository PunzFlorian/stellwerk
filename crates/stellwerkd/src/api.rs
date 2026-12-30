//! HTTP API, served over a Unix socket.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_lite::{StreamExt, stream};
use serde::Deserialize;
use stellwerk_core::{LeaseError, MAX_TTL, ReadPolicy, Token};
use stellwerk_proto as proto;
use tokio::sync::oneshot;

use crate::daemon::{Cmd, Event, GUARD_LIMIT, Guard, Msg, Op, Shared};
use crate::error::{ApiError, lease_info};
use crate::hw::IdfImage;

/// Longest a serial long-poll waits.
pub const MAX_WAIT: Duration = Duration::from_secs(25);
/// How often a client waiting in line looks whether it can have the board. A lease can
/// end in many ways, some without an event, so there is no wake-up.
const RECHECK: Duration = Duration::from_millis(200);

type Sh = State<Arc<Shared>>;
type ApiResult<T> = Result<T, ApiError>;

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/boards", get(list))
        .route("/boards/{id}/attach", post(attach))
        .route("/boards/{id}/detach", post(detach))
        .route("/boards/{id}/lease", post(claim).put(renew).delete(release))
        .route("/boards/{id}/line", post(wait_in_line))
        .route("/waits/{id}", get(wait_state))
        .route("/boards/{id}/guard", post(guard))
        .route("/boards/{id}/flash", post(flash))
        .route("/boards/{id}/reset", post(reset))
        .route("/boards/{id}/serial", get(read_serial).post(write_serial))
        .with_state(shared)
}

async fn list(State(sh): Sh) -> Json<Vec<proto::Board>> {
    let st = sh.lock();
    let now = Instant::now();
    let mut boards: Vec<_> = st
        .boards
        .iter()
        .map(|(id, e)| proto::Board {
            id: id.clone(),
            chip: e.chip.clone(),
            state: e.state,
            lease: st
                .reg
                .status(id, now)
                .and_then(|s| s.lease)
                .map(|l| lease_info(&l)),
        })
        .collect();
    // Unplugged boards whose lease is still live.
    boards.extend(
        st.reg
            .list(now)
            .into_iter()
            .filter(|s| !st.boards.contains_key(&s.id))
            .map(|s| proto::Board {
                id: s.id,
                chip: None,
                state: proto::BoardState::Absent,
                lease: s.lease.as_ref().map(lease_info),
            }),
    );
    boards.sort_by(|a, b| a.id.cmp(&b.id));
    Json(boards)
}

async fn attach(State(sh): Sh, Path(id): Path<String>) -> ApiResult<StatusCode> {
    discovery(&sh, |r| Event::Attach(id, r)).await
}

async fn detach(State(sh): Sh, Path(id): Path<String>) -> ApiResult<StatusCode> {
    discovery(&sh, |r| Event::Detach(id, r)).await
}

async fn discovery(
    sh: &Shared,
    event: impl FnOnce(crate::daemon::Reply) -> Event,
) -> ApiResult<StatusCode> {
    let (tx, rx) = oneshot::channel();
    sh.events
        .send(event(tx))
        .map_err(|_| ApiError::shutting_down())?;
    rx.await.map_err(|_| ApiError::shutting_down())??;
    Ok(StatusCode::NO_CONTENT)
}

async fn claim(
    State(sh): Sh,
    Path(id): Path<String>,
    body: Result<Json<proto::ClaimRequest>, JsonRejection>,
) -> ApiResult<Json<proto::ClaimResponse>> {
    let Json(req) = body.map_err(|e| ApiError::bad_request(e.body_text()))?;
    let token = new_token()?;
    let mut st = sh.lock();
    Ok(Json(try_claim(&mut st, &id, &req, &token, Instant::now())?))
}

fn new_token() -> ApiResult<Token> {
    let mut secret = [0u8; 16];
    getrandom::fill(&mut secret).map_err(|e| ApiError::hardware(format!("getrandom: {e}")))?;
    Ok(Token::from_bytes(secret))
}

/// One line, and no terminal escapes: clients print it as it is.
fn one_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

/// Why a client that is not next in line, or any during a guard, cannot have board `id`.
fn taken(st: &crate::daemon::State, id: &str, now: Instant) -> ApiError {
    let lease = match st.reg.check(id, None, now) {
        Err(LeaseError::Busy(l)) => Some(l),
        Err(LeaseError::NotHeld) | Ok(_) => None,
        Err(e) => return not_ready(st, id, e),
    };
    match (st.guard(id, now), lease) {
        (Some(guard), lease) => ApiError::busy_guarded(guard, lease.as_ref(), now),
        (None, Some(l)) => LeaseError::Busy(l).into(),
        (None, None) => ApiError::line(),
    }
}

/// Claim board `id` under `token`, unless it is guarded or someone else is next in line.
fn try_claim(
    st: &mut crate::daemon::State,
    id: &str,
    req: &proto::ClaimRequest,
    token: &Token,
    now: Instant,
) -> ApiResult<proto::ClaimResponse> {
    let next = st.lines.get(id).and_then(|l| l.front());
    if st.guard(id, now).is_some() || next.is_some_and(|t| t != token) {
        return Err(taken(st, id, now));
    }
    let read = match req.read {
        proto::ReadPolicy::Public => ReadPolicy::Public,
        proto::ReadPolicy::Private => ReadPolicy::Private,
    };
    let token = st
        .reg
        .claim(
            id,
            one_line(&req.holder),
            one_line(&req.purpose),
            read,
            Duration::from_secs(req.ttl_secs),
            *token.as_bytes(),
            now,
        )
        .map_err(|e| not_ready(st, id, e))?;
    st.lease_changed(id, now);
    Ok(proto::ClaimResponse {
        token: to_hex(token.as_bytes()),
        lease: current_lease(&st.reg, id, now)?,
    })
}

#[derive(Deserialize)]
struct LineQuery {
    limit_secs: Option<u64>,
}

/// Claim a board; if it is busy, wait in line for it. Answers in lines of JSON, see
/// [`proto::LineEvent`].
async fn wait_in_line(
    State(sh): Sh,
    Path(id): Path<String>,
    query: Result<Query<LineQuery>, QueryRejection>,
    body: Result<Json<proto::ClaimRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Query(q) = query.map_err(|e| ApiError::bad_request(e.body_text()))?;
    let Json(req) = body.map_err(|e| ApiError::bad_request(e.body_text()))?;
    // A claim on a busy board does not look at the TTL. Refuse it now, not after the wait.
    if !(1..=MAX_TTL.as_secs()).contains(&req.ttl_secs) {
        return Err(LeaseError::InvalidTtl.into());
    }
    let limit = q.limit_secs.map(Duration::from_secs);
    let place = Place {
        deadline: limit.and_then(|l| Instant::now().checked_add(l)),
        token: new_token()?,
        wait: to_hex(new_token()?.as_bytes()),
        sh,
        id,
        req,
    };
    let first = place.join()?;
    // The stream owns the place, so a closed connection drops it.
    let rest = stream::unfold(place, |p| async {
        let event = p.next().await?;
        Some((event, p))
    });
    let lines = stream::once(first).chain(rest).map(|event| {
        let mut line = serde_json::to_vec(&event).expect("plain data");
        line.push(b'\n');
        Ok::<_, Infallible>(line)
    });
    Ok(Response::new(Body::from_stream(lines)))
}

/// How the wait `wait` stands. Only reports: the id gives no access to the lease.
async fn wait_state(State(sh): Sh, Path(wait): Path<String>) -> ApiResult<Json<proto::Wait>> {
    let st = sh.lock();
    let now = Instant::now();
    let (board, token) = st.waits.get(&wait).ok_or_else(ApiError::no_wait)?;
    let line = st.lines.get(board);
    let state = if let Some(i) = line.and_then(|l| l.iter().position(|t| t == token)) {
        proto::WaitState::Waiting {
            place: i + 1,
            busy: taken(&st, board, now).into(),
        }
    } else if let Some(l) = st.reg.held(board, token, now) {
        proto::WaitState::Granted(lease_info(&l))
    } else {
        proto::WaitState::Passed
    };
    Ok(Json(proto::Wait {
        board: board.clone(),
        state,
    }))
}

/// One client's place in the line for a board. Dropped when its connection closes: then
/// it leaves the line, and a lease it has not confirmed by a renew is released.
struct Place {
    sh: Arc<Shared>,
    id: String,
    req: proto::ClaimRequest,
    token: Token,
    /// The id to look this wait up with; not secret, unlike `token`.
    wait: String,
    deadline: Option<Instant>,
}

impl Place {
    /// Get the lease at once, or join the line if the board is busy.
    fn join(&self) -> ApiResult<proto::LineEvent> {
        let mut st = self.sh.lock();
        let e = match self.claim(&mut st) {
            Ok(r) => return Ok(proto::LineEvent::Granted(r)),
            Err(e) => e,
        };
        let lease = st.reg.status(&self.id, Instant::now());
        let queued = st.lines.get(&self.id).is_some_and(|l| !l.is_empty());
        let busy = match (e.code, lease.and_then(|s| s.lease)) {
            ("busy", _) => e,
            // Connected but not usable right now, for example after a replug: it can
            // still be leased or have a line.
            ("held_elsewhere" | "hardware", Some(l)) => LeaseError::Busy(l).into(),
            ("held_elsewhere" | "hardware", None) if queued => ApiError::line(),
            _ => return Err(e),
        };
        let line = st.lines.entry(self.id.clone()).or_default();
        line.push_back(self.token.clone());
        let place = line.len();
        let wait = (self.id.clone(), self.token.clone());
        st.waits.insert(self.wait.clone(), wait);
        Ok(proto::LineEvent::Waiting {
            wait: self.wait.clone(),
            place,
            busy: busy.into(),
        })
    }

    fn claim(&self, st: &mut crate::daemon::State) -> ApiResult<proto::ClaimResponse> {
        if *self.sh.shutdown.borrow() {
            return Err(ApiError::shutting_down());
        }
        let r = try_claim(st, &self.id, &self.req, &self.token, Instant::now())?;
        self.leave(st);
        st.unconfirmed.insert(self.id.clone(), self.token.clone());
        Ok(r)
    }

    fn leave(&self, st: &mut crate::daemon::State) {
        if let Some(line) = st.lines.get_mut(&self.id) {
            line.retain(|t| *t != self.token);
        }
    }

    /// The end of the wait. After that, None: at once if the wait failed, else on
    /// shutdown. Until then, the open answer shows whether the client is still there.
    async fn next(&self) -> Option<proto::LineEvent> {
        let waiting = |st: &crate::daemon::State| {
            let line = st.lines.get(&self.id);
            line.is_some_and(|l| l.contains(&self.token))
        };
        while waiting(&self.sh.lock()) {
            tokio::time::sleep(RECHECK).await;
            let mut st = self.sh.lock();
            let mut e = match self.claim(&mut st) {
                Ok(r) => return Some(proto::LineEvent::Granted(r)),
                Err(e) => e,
            };
            // Leased, unplugged, held by another process, or being re-attached.
            if ["busy", "absent", "held_elsewhere", "hardware"].contains(&e.code) {
                if self.deadline.is_none_or(|d| Instant::now() < d) {
                    continue;
                }
                e.code = "busy";
            }
            self.leave(&mut st);
            return Some(proto::LineEvent::Failed(e.into()));
        }
        if self.sh.lock().unconfirmed.get(&self.id) == Some(&self.token) {
            let _ = self.sh.shutdown.subscribe().wait_for(|s| *s).await;
        }
        None
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut st = self.sh.lock();
        self.leave(&mut st);
        st.waits.remove(&self.wait);
        if st.unconfirmed.get(&self.id) == Some(&self.token) {
            st.unconfirmed.remove(&self.id);
            let now = Instant::now();
            if st.reg.release(&self.id, &self.token, now).is_ok() {
                st.lease_changed(&self.id, now);
            }
        }
    }
}

/// Guard a board for as long as the connection is open. See [`proto::GuardRequest`].
async fn guard(
    State(sh): Sh,
    Path(id): Path<String>,
    body: Result<Json<proto::GuardRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(req) = body.map_err(|e| ApiError::bad_request(e.body_text()))?;
    let token = new_token()?;
    let lease = begin_guard(&sh, &id, &req, &token)?;
    let open = OpenGuard { sh, id, token };
    let mut line = serde_json::to_vec(&proto::GuardResponse { lease }).expect("plain data");
    line.push(b'\n');
    // The stream owns the guard, so a closed connection drops it.
    let rest = stream::unfold(open, |open| async move {
        let mut shutdown = open.sh.shutdown.subscribe();
        tokio::select! {
            _ = tokio::time::sleep(GUARD_LIMIT) => {}
            _ = shutdown.wait_for(|s| *s) => {}
        }
        None
    });
    let lines = stream::once(line).chain(rest).map(Ok::<_, Infallible>);
    Ok(Response::new(Body::from_stream(lines)))
}

/// Returns the lease that the guard goes over.
fn begin_guard(
    sh: &Shared,
    id: &str,
    req: &proto::GuardRequest,
    token: &Token,
) -> ApiResult<Option<proto::LeaseInfo>> {
    let mut st = sh.lock();
    let now = Instant::now();
    if *sh.shutdown.borrow() {
        return Err(ApiError::shutting_down());
    }
    let lease = match st.reg.check(id, None, now) {
        Err(LeaseError::Busy(l)) if l.read == ReadPolicy::Public => Some(l),
        Err(LeaseError::NotHeld) | Ok(_) => None,
        Err(e) => return Err(not_ready(&st, id, e)),
    };
    if st.reg.running(id) {
        return Err(ApiError::operation_running());
    }
    if let Some(other) = st.guard(id, now) {
        return Err(ApiError::busy_guarded(other, lease.as_ref(), now));
    }
    // Free only until the next in line looks again. Without this, one guard after the other
    // could keep the line waiting for good.
    if lease.is_none() && st.lines.get(id).is_some_and(|l| !l.is_empty()) {
        return Err(ApiError::line());
    }
    let guard = Guard {
        token: token.clone(),
        name: one_line(&req.name),
        purpose: one_line(&req.purpose),
        ends_at: now + GUARD_LIMIT,
    };
    st.guards.insert(id.to_owned(), guard);
    Ok(lease.as_ref().map(lease_info))
}

/// The connection of a guard's program. The guard ends when this is dropped.
struct OpenGuard {
    sh: Arc<Shared>,
    id: String,
    token: Token,
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let mut st = self.sh.lock();
        // Past its limit, another one can have taken its place.
        if st
            .guards
            .get(&self.id)
            .is_some_and(|g| g.token == self.token)
        {
            st.guards.remove(&self.id);
        }
    }
}

async fn renew(
    State(sh): Sh,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<proto::RenewRequest>, JsonRejection>,
) -> ApiResult<Json<proto::LeaseInfo>> {
    let token = required_token(&headers)?;
    let Json(req) = body.map_err(|e| ApiError::bad_request(e.body_text()))?;
    let mut st = sh.lock();
    let now = Instant::now();
    st.reg
        .renew(&id, &token, Duration::from_secs(req.ttl_secs), now)?;
    st.unconfirmed.remove(&id);
    Ok(Json(current_lease(&st.reg, &id, now)?))
}

async fn release(
    State(sh): Sh,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let token = required_token(&headers)?;
    let mut st = sh.lock();
    let now = Instant::now();
    st.reg.release(&id, &token, now)?;
    st.lease_changed(&id, now);
    Ok(StatusCode::NO_CONTENT)
}

async fn flash(
    State(sh): Sh,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<proto::FlashRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let token = required_token(&headers)?;
    let Json(req) = body.map_err(|e| ApiError::bad_request(e.body_text()))?;
    for p in [&req.elf, &req.bootloader, &req.partition_table] {
        if !p.is_absolute() {
            return Err(ApiError::bad_request(format!(
                "path must be absolute: {}",
                p.display()
            )));
        }
    }
    let image = IdfImage {
        elf: req.elf,
        bootloader: req.bootloader,
        partition_table: req.partition_table,
        app_partition: req.app_partition,
    };
    Ok(match command(&sh, &id, token, Op::Flash(image)).await? {
        Some(note) => Json(proto::FlashResponse { note }).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

async fn reset(State(sh): Sh, Path(id): Path<String>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let token = required_token(&headers)?;
    command(&sh, &id, token, Op::Reset).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn write_serial(
    State(sh): Sh,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let token = required_token(&headers)?;
    command(&sh, &id, token, Op::Write(body.to_vec())).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Queue `op` on the board's thread and wait for it. The thread checks the lease when
/// the command starts. Returns a note for the caller, if there is one.
async fn command(sh: &Shared, id: &str, token: Token, op: Op) -> ApiResult<Option<String>> {
    let inbox = {
        let st = sh.lock();
        let cmd = st.boards.get(id).and_then(|e| e.cmd.clone());
        cmd.ok_or_else(|| not_ready(&st, id, LeaseError::Absent))?
    };
    let (reply, rx) = oneshot::channel();
    inbox
        .send(Msg::Cmd(Cmd { op, token, reply }))
        .map_err(|_| ApiError::hardware("board is being re-attached, retry"))?;
    rx.await
        .map_err(|_| ApiError::hardware("board is being re-attached, retry"))?
}

#[derive(Deserialize)]
struct SerialQuery {
    #[serde(default)]
    since: u64,
    #[serde(default)]
    wait_ms: u64,
}

/// Serial output from offset `since`. Waits up to `wait_ms` (capped at [`MAX_WAIT`]) for
/// data if there is none yet.
async fn read_serial(
    State(sh): Sh,
    Path(id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<SerialQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let token = optional_token(&headers)?;
    let Query(q) = query.map_err(|e| ApiError::bad_request(e.body_text()))?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(q.wait_ms).min(MAX_WAIT);
    let mut shutdown = sh.shutdown.subscribe();
    loop {
        let mut end = {
            let mut st = sh.lock();
            let now = Instant::now();
            st.reg
                .can_read(&id, token.as_ref(), now)
                .map_err(|e| not_ready(&st, &id, e))?;
            let ring = st.ring(&id, now);
            let (start, data) = ring.read(q.since);
            if !data.is_empty() || tokio::time::Instant::now() >= deadline || *shutdown.borrow() {
                let next = start + data.len() as u64;
                return Ok((
                    [
                        (proto::SERIAL_START_HEADER, start.to_string()),
                        (proto::SERIAL_NEXT_HEADER, next.to_string()),
                    ],
                    data,
                )
                    .into_response());
            }
            ring.end_tx.subscribe()
        };
        tokio::select! {
            _ = end.changed() => {}
            _ = tokio::time::sleep_until(deadline) => {}
            _ = shutdown.wait_for(|s| *s) => {}
        }
    }
}

/// `e`, except that `Absent` for a board that is connected but not attached says why.
fn not_ready(st: &crate::daemon::State, id: &str, e: LeaseError) -> ApiError {
    if e != LeaseError::Absent {
        return e.into();
    }
    let Some(entry) = st.boards.get(id) else {
        return ApiError::absent(id);
    };
    let conflict = |code, message: String| ApiError::new(StatusCode::CONFLICT, code, message);
    match entry.state {
        proto::BoardState::Unsupported => conflict(
            "unsupported",
            format!(
                "unsupported chip: {}",
                entry.chip.as_deref().unwrap_or("unknown")
            ),
        ),
        proto::BoardState::HeldElsewhere => {
            conflict("held_elsewhere", "board is held by another process".into())
        }
        proto::BoardState::Detached if entry.want => {
            ApiError::hardware("board is being re-attached, retry")
        }
        proto::BoardState::Detached => {
            conflict("detached", "board is detached, attach it first".into())
        }
        proto::BoardState::Attached | proto::BoardState::Absent => ApiError::absent(id),
    }
}

fn current_lease(
    reg: &stellwerk_core::Registry,
    id: &str,
    now: Instant,
) -> ApiResult<proto::LeaseInfo> {
    let lease = reg.status(id, now).and_then(|s| s.lease);
    Ok(lease_info(&lease.ok_or(LeaseError::NotHeld)?))
}

fn required_token(headers: &HeaderMap) -> ApiResult<Token> {
    optional_token(headers)?.ok_or_else(|| ApiError::unauthorized("missing bearer token"))
}

fn optional_token(headers: &HeaderMap) -> ApiResult<Option<Token>> {
    let Some(value) = headers.get(AUTHORIZATION) else {
        return Ok(None);
    };
    value
        .to_str()
        .ok()
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(from_hex)
        .map(|b| Some(Token::from_bytes(b)))
        .ok_or_else(|| ApiError::unauthorized("bad bearer token: want 32 hex characters"))
}

fn to_hex(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}
