//! HTTP API, served over a Unix socket.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use stellwerk_core::{LeaseError, ReadPolicy, Token};
use stellwerk_proto as proto;
use tokio::sync::oneshot;

use crate::daemon::{Cmd, Event, Msg, Op, Shared};
use crate::error::{ApiError, lease_info};
use crate::hw::IdfImage;

/// Longest a serial long-poll waits.
pub const MAX_WAIT: Duration = Duration::from_secs(25);

type Sh = State<Arc<Shared>>;
type ApiResult<T> = Result<T, ApiError>;

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/boards", get(list))
        .route("/boards/{id}/attach", post(attach))
        .route("/boards/{id}/detach", post(detach))
        .route("/boards/{id}/lease", post(claim).put(renew).delete(release))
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
    let mut secret = [0u8; 16];
    getrandom::fill(&mut secret).map_err(|e| ApiError::hardware(format!("getrandom: {e}")))?;
    let read = match req.read {
        proto::ReadPolicy::Public => ReadPolicy::Public,
        proto::ReadPolicy::Private => ReadPolicy::Private,
    };
    let mut st = sh.lock();
    let now = Instant::now();
    let token = st
        .reg
        .claim(
            &id,
            // One line each, and no terminal escapes: clients print them as they are.
            req.holder.replace(char::is_control, " "),
            req.purpose.replace(char::is_control, " "),
            read,
            Duration::from_secs(req.ttl_secs),
            secret,
            now,
        )
        .map_err(|e| not_ready(&st, &id, e))?;
    st.lease_changed(&id, now);
    Ok(Json(proto::ClaimResponse {
        token: to_hex(token.as_bytes()),
        lease: current_lease(&st.reg, &id, now)?,
    }))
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
) -> ApiResult<StatusCode> {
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
    command(&sh, &id, token, Op::Flash(image)).await
}

async fn reset(State(sh): Sh, Path(id): Path<String>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let token = required_token(&headers)?;
    command(&sh, &id, token, Op::Reset).await
}

async fn write_serial(
    State(sh): Sh,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let token = required_token(&headers)?;
    command(&sh, &id, token, Op::Write(body.to_vec())).await
}

/// Queue `op` on the board's thread and wait for it. The thread checks the lease when
/// the command starts.
async fn command(sh: &Shared, id: &str, token: Token, op: Op) -> ApiResult<StatusCode> {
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
        .map_err(|_| ApiError::hardware("board is being re-attached, retry"))??;
    Ok(StatusCode::NO_CONTENT)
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
    let Some(entry) = st.boards.get(id).filter(|_| e == LeaseError::Absent) else {
        return e.into();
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
        proto::BoardState::Attached | proto::BoardState::Absent => e.into(),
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
