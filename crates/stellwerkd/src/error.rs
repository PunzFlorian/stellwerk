//! API errors: an HTTP status plus the JSON body `{code, message, lease?}`.

use std::time::{Duration, Instant};

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use stellwerk_core::{LeaseError, LeaseInfo, ReadPolicy};
use stellwerk_proto as proto;

use crate::daemon::Guard;

#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub lease: Option<proto::LeaseInfo>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            lease: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn unauthorized(message: &str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn absent(id: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "absent",
            format!("board {id} not present"),
        )
    }

    pub fn hardware(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "hardware", message)
    }

    pub fn shutting_down() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting_down",
            "daemon is shutting down",
        )
    }

    /// The board is free, but not for a claim that is not next in line.
    pub fn line() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "busy",
            "busy, others are waiting in line for it",
        )
    }

    pub fn no_wait() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "no_wait",
            "no such wait: the place in line is gone, or the id is wrong",
        )
    }

    pub fn write_timeout() -> Self {
        Self::new(
            StatusCode::GATEWAY_TIMEOUT,
            "write_timeout",
            "serial write timed out, part of it may still arrive: the firmware is not reading its console, or too slowly for the time left on the lease",
        )
    }

    pub fn port_in_use() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "port_in_use",
            "a program is connected to the board's serial port; to send yourself, release the board and claim it as private",
        )
    }

    /// A guard cannot begin now.
    pub fn operation_running() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "running",
            "an operation (flash, reset or serial write) is running on this board, try again when it ends",
        )
    }

    /// A flash, reset or serial write during `guard`.
    pub fn guarded(guard: &Guard, now: Instant) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "guarded",
            format!(
                "flash, reset and serial input are blocked by {}",
                guard.describe(now)
            ),
        )
    }

    /// A claim or detach during `guard`. `lease` is the live one, if there is one.
    pub fn busy_guarded(guard: &Guard, lease: Option<&LeaseInfo>, now: Instant) -> Self {
        Self {
            lease: lease.map(lease_info),
            ..Self::new(
                StatusCode::CONFLICT,
                "busy",
                format!("busy, guarded by {}", guard.describe(now)),
            )
        }
    }

    pub fn would_not_start(why: &str) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "would_not_start",
            format!("nothing written, board restarted: {why}"),
        )
    }

    pub fn lease_expiring(left: Duration) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "lease_expiring",
            format!("lease expires in {}s, renew first", left.as_secs()),
        )
    }
}

impl From<LeaseError> for ApiError {
    fn from(e: LeaseError) -> Self {
        let (status, code) = match &e {
            LeaseError::Busy(_) => (StatusCode::CONFLICT, "busy"),
            LeaseError::NotHeld => (StatusCode::FORBIDDEN, "not_held"),
            LeaseError::Absent => (StatusCode::NOT_FOUND, "absent"),
            LeaseError::InvalidTtl => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_ttl"),
            LeaseError::Running => (StatusCode::CONFLICT, "running"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        let lease = match &e {
            LeaseError::Busy(l) => Some(lease_info(l)),
            _ => None,
        };
        Self {
            status,
            code,
            message: e.to_string(),
            lease,
        }
    }
}

impl From<ApiError> for proto::ErrorBody {
    fn from(e: ApiError) -> Self {
        Self {
            code: e.code.into(),
            message: e.message,
            lease: e.lease,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(proto::ErrorBody::from(self))).into_response()
    }
}

pub fn lease_info(l: &LeaseInfo) -> proto::LeaseInfo {
    proto::LeaseInfo {
        holder: l.holder.clone(),
        purpose: l.purpose.clone(),
        read: match l.read {
            ReadPolicy::Private => proto::ReadPolicy::Private,
            _ => proto::ReadPolicy::Public,
        },
        expires_in_secs: l.expires_in.as_secs(),
    }
}
