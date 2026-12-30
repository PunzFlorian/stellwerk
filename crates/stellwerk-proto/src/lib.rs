//! Request and response bodies of the stellwerkd API, shared by the daemon and clients.
//!
//! Durations are whole seconds. A token is 32 lowercase hex characters, sent as
//! `Authorization: Bearer <token>`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Response header of `GET /boards/{id}/serial`: offset of the first byte returned.
/// Larger than the requested `since` when older bytes were dropped or cleared.
pub const SERIAL_START_HEADER: &str = "stellwerk-start";
/// Response header of `GET /boards/{id}/serial`: the `since` for the next read.
pub const SERIAL_NEXT_HEADER: &str = "stellwerk-next";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadPolicy {
    /// Everyone may read the board's serial output.
    #[default]
    Public,
    /// Only the lease holder may read it.
    Private,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseInfo {
    pub holder: String,
    pub purpose: String,
    pub read: ReadPolicy,
    pub expires_in_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardState {
    /// The daemon holds the board; it can be leased.
    Attached,
    /// Another process holds the board's JTAG interface or serial port.
    HeldElsewhere,
    /// Not a chip Stellwerk supports (`chip` says what was found); never attached.
    Unsupported,
    /// Connected, not held by the daemon: manual mode, a detach, or an attach that
    /// failed and is retried.
    Detached,
    /// Unplugged, but its lease is still live.
    Absent,
}

/// A connected board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    /// USB serial number, for example `02:00:00:00:00:01`.
    pub id: String,
    /// `esp32s3` once attached; for an unsupported board, what its IDCODE scan found.
    pub chip: Option<String>,
    pub state: BoardState,
    pub lease: Option<LeaseInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub holder: String,
    pub purpose: String,
    /// Public when left out.
    #[serde(default)]
    pub read: ReadPolicy,
    pub ttl_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimResponse {
    pub token: String,
    pub lease: LeaseInfo,
}

/// One line of the answer to `POST /boards/{id}/line`, as JSON. That request takes a
/// [`ClaimRequest`] and, as `limit_secs` in the query, how long to wait; without it there
/// is no limit. Closing the connection leaves the line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEvent {
    /// Sent once, if the board is busy: `place` 1 is next, `busy` says who holds it.
    /// `wait` is the id for `GET /waits/{id}`.
    Waiting {
        wait: String,
        place: usize,
        busy: ErrorBody,
    },
    /// The client has the lease. It must renew it before it closes the connection:
    /// until then, the daemon takes the client for gone and releases the lease.
    Granted(ClaimResponse),
    /// The wait is over without a lease.
    Failed(ErrorBody),
}

/// The answer to `GET /waits/{id}`, for as long as the waiting client is connected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    pub board: String,
    pub state: WaitState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitState {
    /// In line: `place` 1 is next, `busy` says why it cannot have the board yet.
    Waiting { place: usize, busy: ErrorBody },
    /// The client has the lease.
    Granted(LeaseInfo),
    /// The client had the lease, and it has ended.
    Passed,
}

/// Body of `POST /boards/{id}/guard`: for an operation on the virtual serial port that must
/// not be interrupted, while the board is free or somebody else has a public lease. Until the
/// guard ends, flash, reset and serial input over this API fail with `guarded`, and nobody
/// new gets the board. Refused with `busy` while the board is free and others wait in line.
///
/// The guard lasts as long as the connection, but at most 10 minutes: then the answer ends.
/// Keep both directions open: shutting down the sending side ends the guard too.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardRequest {
    /// The program, and what it does; shown to those whom the guard refuses.
    pub name: String,
    pub purpose: String,
}

/// The first line of the answer, as JSON. Nothing follows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardResponse {
    /// The lease on the board when the guard began.
    pub lease: Option<LeaseInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewRequest {
    pub ttl_secs: u64,
}

/// An ESP-IDF image. Paths must be absolute: the daemon does not share the client's
/// working directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashRequest {
    pub elf: PathBuf,
    pub bootloader: PathBuf,
    pub partition_table: PathBuf,
    /// Default: `factory`, or `ota_0` if the partition table has no factory partition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_partition: Option<String>,
}

/// The answer to a flash that the caller should know something about; without a note the
/// answer is empty (204).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashResponse {
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// Stable machine-readable code, for example `busy` or `not_held`.
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseInfo>,
}

/// The API socket: `$STELLWERK_SOCKET`, else `stellwerk.sock` in `$TMPDIR` (macOS) or
/// `$XDG_RUNTIME_DIR` (elsewhere). `var` reads an environment variable.
pub fn socket_path(var: impl Fn(&str) -> Option<OsString>, macos: bool) -> Result<PathBuf, String> {
    if let Some(p) = var("STELLWERK_SOCKET").filter(|p| !p.is_empty()) {
        return Ok(p.into());
    }
    let dir = if macos { "TMPDIR" } else { "XDG_RUNTIME_DIR" };
    match var(dir).filter(|d| !d.is_empty()) {
        Some(d) => Ok(Path::new(&d).join("stellwerk.sock")),
        None => Err(format!("set STELLWERK_SOCKET or {dir}")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn socket_path_resolution() {
        let env = |pairs: &'static [(&str, &str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.into())
        };
        let p = super::socket_path(
            env(&[("STELLWERK_SOCKET", "/s.sock"), ("TMPDIR", "/t")]),
            true,
        );
        assert_eq!(p.unwrap(), std::path::Path::new("/s.sock"));
        let p = super::socket_path(env(&[("TMPDIR", "/t/")]), true);
        assert_eq!(p.unwrap(), std::path::Path::new("/t/stellwerk.sock"));
        let p = super::socket_path(env(&[("XDG_RUNTIME_DIR", "/run/user/1")]), false);
        assert_eq!(
            p.unwrap(),
            std::path::Path::new("/run/user/1/stellwerk.sock")
        );
        assert!(super::socket_path(env(&[("TMPDIR", "/t")]), false).is_err());
    }
}
